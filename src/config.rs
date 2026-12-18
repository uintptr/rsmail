//! Server settings, read once at startup. Each one is a command-line flag that falls back to
//! an environment variable (which `.env` may set) and then to a default, so a Docker setup
//! can use either. The secret key is the exception: it comes from the environment or a
//! file, never from a flag, so it cannot show in the process list.
//!
//! Only server-wide settings live here. Mail accounts are stored in the database and are
//! added from the web UI.

use std::env;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clap::{CommandFactory, FromArgMatches, Parser};
use ipnet::IpNet;
use secrecy::{ExposeSecret, SecretBox, SecretString};
use thiserror::Error;

use crate::crypto::KEY_LEN;
use crate::extract::{Readable, TextKind};

const SECRET_KEY: &str = "RSMAIL_SECRET_KEY";

/// The kernel's IPv4 routing table, where `gateway` in the trusted proxies is looked up.
const ROUTE_TABLE: &str = "/proc/net/route";

/// Printed after the options by `--help`.
const KEY_HELP: &str = "\
The secret key that encrypts stored mail passwords comes from RSMAIL_SECRET_KEY (32 bytes
in base64, e.g. from `openssl rand -base64 32`) or from --key-file. It is not a flag, so
it never shows in the process list.";

/// Reads an address to listen on. IPv6 may be written in URL brackets: `[::]`.
fn parse_address(value: &str) -> Result<IpAddr, String> {
    let bare = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(value);
    bare.parse()
        .map_err(|_| format!("{value:?} is not an IP address (for example 0.0.0.0)"))
}

/// One entry of the trusted proxies, as written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Proxy {
    /// An address or network.
    Net(IpNet),
    /// `gateway`: the default gateway, looked up at startup. In a container on a Docker
    /// network that is the host, where connections to a published port come from.
    Gateway,
}

/// Reads one trusted proxy: `gateway`, a CIDR, or a bare address meaning a /32 or /128
/// network.
fn parse_proxy(value: &str) -> Result<Proxy, String> {
    let entry = value.trim();
    if entry.eq_ignore_ascii_case("gateway") {
        return Ok(Proxy::Gateway);
    }
    entry
        .parse::<IpNet>()
        .or_else(|_| entry.parse::<IpAddr>().map(IpNet::from))
        .map(Proxy::Net)
        .map_err(|_| format!("{entry:?} is not an IP address, a CIDR or `gateway`"))
}

/// Reads an IPv4 address as `/proc/net/route` prints it: hex digits of the address's four
/// bytes taken as one native-endian integer, so `to_ne_bytes` gives them back in order.
fn route_address(hex: &str) -> Option<Ipv4Addr> {
    let value = u32::from_str_radix(hex, 16).ok()?;
    Some(Ipv4Addr::from(value.to_ne_bytes()))
}

/// The gateways of the default routes in a `/proc/net/route` table.
///
/// Each line after the header is `Iface Destination Gateway Flags RefCnt Use Metric Mask
/// ...`. A default route has destination and mask 0 and the gateway flag.
fn default_gateways(table: &str) -> impl Iterator<Item = Ipv4Addr> + '_ {
    /// `RTF_GATEWAY` from the kernel: the route goes through the router in `Gateway`.
    const GATEWAY_FLAG: u16 = 0x2;
    table.lines().skip(1).filter_map(|line| {
        // `?` inside this closure returns `None` for the line, which `filter_map` skips.
        let mut fields = line.split_whitespace();
        let (_iface, destination, gateway, flags) = (
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        );
        let mask = fields.nth(3)?;
        let flags = u16::from_str_radix(flags, 16).ok()?;
        let default = route_address(destination)?.is_unspecified()
            && route_address(mask)?.is_unspecified()
            && flags & GATEWAY_FLAG != 0;
        if default {
            route_address(gateway)
        } else {
            None
        }
    })
}

/// Reduces a URL to the origin a browser sends: lowercase `scheme://host[:port]`.
fn parse_origin(raw: &str) -> Result<String, String> {
    let (scheme, rest) = raw
        .trim()
        .split_once("://")
        .ok_or("must start with http:// or https://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("must start with http:// or https://".to_owned());
    }
    let authority = rest
        .split_once('/')
        .map_or(rest, |(authority, _)| authority);
    if authority.is_empty() {
        return Err("has no host".to_owned());
    }
    Ok(format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

/// The command line. A flag that is absent falls back to the variable named in its `env`.
#[derive(Debug, Parser)]
#[command(
    version,
    about = "Self-hosted webmail that syncs in the background.",
    after_help = KEY_HELP
)]
pub struct Args {
    /// File holding the secret key in base64, e.g. a Docker secret. Replaces
    /// RSMAIL_SECRET_KEY.
    #[arg(short = 'k', long, env = "RSMAIL_SECRET_KEY_FILE", value_name = "PATH")]
    key_file: Option<PathBuf>,

    /// SQLite database file.
    #[arg(
        long = "db",
        env = "RSMAIL_DB_PATH",
        value_name = "PATH",
        default_value = "/data/rsmail.db"
    )]
    db_path: PathBuf,

    /// Most disk space, in MiB, for downloaded attachments (kept in an `attachments`
    /// folder next to the database). The least recently used go first.
    #[arg(
        long = "cache-mb",
        env = "RSMAIL_CACHE_MB",
        value_name = "MIB",
        default_value_t = 1024,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    cache_mb: u64,

    /// Kinds of attachments whose text is downloaded in the background and searched,
    /// comma-separated: pdf; text (plain text, CSV, HTML, calendar invitations, attached
    /// emails); office (.docx, .xlsx, .pptx); opendocument (.odt, .ods, .odp); or none.
    #[arg(
        long = "attachment-text",
        env = "RSMAIL_ATTACHMENT_TEXT",
        value_name = "KINDS",
        value_enum,
        value_delimiter = ',',
        default_values_t = [TextKind::Pdf, TextKind::Text]
    )]
    attachment_text: Vec<TextKind>,

    /// Address to listen on; 0.0.0.0 means every interface.
    #[arg(
        short = 'a',
        long,
        env = "RSMAIL_ADDRESS",
        value_name = "IP",
        default_value = "0.0.0.0",
        value_parser = parse_address
    )]
    address: IpAddr,

    /// Port to listen on.
    #[arg(
        short = 'p',
        long,
        env = "RSMAIL_PORT",
        default_value_t = 8080,
        value_parser = clap::value_parser!(u16).range(1..)
    )]
    port: u16,

    /// Addresses or networks (comma-separated) allowed to connect and to name the user in
    /// Remote-User: the reverse proxy. `gateway` stands for the default gateway, looked up
    /// at startup: in a container on a Docker network, the host.
    #[arg(
        long,
        env = "RSMAIL_TRUSTED_PROXIES",
        value_name = "LIST",
        value_delimiter = ',',
        required = true,
        value_parser = parse_proxy
    )]
    trusted_proxies: Vec<Proxy>,

    /// The URL the browser uses, e.g. https://mail.example.com. Requests that change
    /// something must come from it.
    #[arg(long = "public-url", env = "RSMAIL_PUBLIC_URL", value_name = "URL", value_parser = parse_origin)]
    public_origin: String,

    /// Debug builds only: the user assumed when a request has no Remote-User header.
    #[arg(long, env = "RSMAIL_DEV_USER", value_name = "NAME", hide = !cfg!(debug_assertions))]
    dev_user: Option<String>,
}

impl Args {
    /// Parses the process's command line like `Args::parse`, except that a variable set to
    /// an empty value counts as unset: `NAME=` in .env, or `${NAME}` of an unset variable
    /// in a compose file, falls back to the default instead of failing.
    ///
    /// Prints `--help`, `--version` or a usage error and exits when appropriate.
    pub fn from_command_line() -> Self {
        let command = Self::command().mut_args(|arg| {
            let empty = arg
                .get_env()
                .and_then(env::var_os)
                .is_some_and(|value| value.is_empty());
            // `None` removes the flag's variable, so clap does not see the empty value.
            if empty {
                arg.env(None::<&'static str>)
            } else {
                arg
            }
        });
        // `from_arg_matches` fails only if the matches do not fit the struct; `exit`
        // prints the error like any other usage error.
        Self::from_arg_matches(&command.get_matches()).unwrap_or_else(|error| error.exit())
    }
}

/// A secret key that cannot be used.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// Neither the variable nor a key file is set.
    #[error("set {SECRET_KEY}, or give a key file with --key-file")]
    MissingKey,
    /// The variable does not hold a valid key.
    #[error("{SECRET_KEY} is invalid: {0}")]
    InvalidKey(String),
    /// The key file cannot be read or holds no valid key.
    #[error("key file {path}: {reason}")]
    KeyFile {
        /// The file, as given.
        path: String,
        /// What is wrong with it.
        reason: String,
    },
    /// The trusted proxies name `gateway`, but no default gateway can be found.
    #[error("RSMAIL_TRUSTED_PROXIES has `gateway`, but {0}")]
    Gateway(String),
}

/// Server settings.
#[derive(Debug)]
pub struct Config {
    /// Key that encrypts stored mail passwords.
    pub secret_key: SecretBox<[u8; KEY_LEN]>,
    /// SQLite database file.
    pub db_path: PathBuf,
    /// Where downloaded attachments are kept: `attachments` next to the database.
    pub cache_dir: PathBuf,
    /// Most bytes of downloaded attachments to keep.
    pub cache_limit: u64,
    /// The search index: `search` next to the database.
    pub search_dir: PathBuf,
    /// The attachments whose text is read for search.
    pub attachment_text: Readable,
    /// Address the HTTP server listens on.
    pub bind: SocketAddr,
    /// Networks allowed to connect and to assert `Remote-User`, i.e. the reverse proxy.
    pub trusted_proxies: Vec<IpNet>,
    /// `scheme://host[:port]` the browser uses. Requests that change state must carry it
    /// as their `Origin`.
    pub public_origin: String,
    /// Debug builds only: user name assumed when a request has no `Remote-User` header.
    pub dev_user: Option<String>,
}

/// Decodes a base64 key. The reason for a failure never quotes the key itself.
fn decode_key(raw: &str) -> Result<SecretBox<[u8; KEY_LEN]>, String> {
    let bytes = STANDARD
        .decode(raw.trim())
        .map_err(|error| error.to_string())?;
    let key: [u8; KEY_LEN] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| format!("must decode to {KEY_LEN} bytes, got {}", bytes.len()))?;
    Ok(SecretBox::new(Box::new(key)))
}

/// Reads the key from a file holding it in base64, like the variable. Surrounding
/// whitespace is ignored.
fn read_key_file(path: &Path) -> Result<SecretBox<[u8; KEY_LEN]>, ConfigError> {
    let failed = |reason: String| ConfigError::KeyFile {
        path: path.display().to_string(),
        reason,
    };
    // A `SecretString` wipes the file's text from memory when it is dropped.
    let raw =
        SecretString::from(fs::read_to_string(path).map_err(|error| failed(error.to_string()))?);
    decode_key(raw.expose_secret()).map_err(failed)
}

/// Turns the trusted proxies as written into networks, replacing `gateway` with the
/// default gateways of the routing table `read_routes` returns. The table is read only when
/// `gateway` is there.
fn resolve_proxies<F>(proxies: &[Proxy], read_routes: F) -> Result<Vec<IpNet>, ConfigError>
where
    F: FnOnce() -> io::Result<String>,
{
    let mut nets: Vec<IpNet> = proxies
        .iter()
        .filter_map(|proxy| match proxy {
            Proxy::Net(net) => Some(*net),
            Proxy::Gateway => None,
        })
        .collect();
    if !proxies.contains(&Proxy::Gateway) {
        return Ok(nets);
    }
    let table = read_routes()
        .map_err(|error| ConfigError::Gateway(format!("reading {ROUTE_TABLE}: {error}")))?;
    let written = nets.len();
    nets.extend(default_gateways(&table).map(|gateway| IpNet::from(IpAddr::V4(gateway))));
    if nets.len() == written {
        return Err(ConfigError::Gateway(format!(
            "{ROUTE_TABLE} has no default route"
        )));
    }
    Ok(nets)
}

impl Config {
    /// Builds the configuration from parsed flags, the key variable's value and a reader of
    /// the routing table. Tests use this to supply both without touching the process's
    /// environment or the machine's routes.
    fn build<F>(
        args: Args,
        key_variable: Option<SecretString>,
        read_routes: F,
    ) -> Result<Self, ConfigError>
    where
        F: FnOnce() -> io::Result<String>,
    {
        // A key file wins over the variable, like flags win over variables.
        let secret_key = match &args.key_file {
            Some(path) => read_key_file(path)?,
            None => {
                let raw = key_variable
                    .filter(|key| !key.expose_secret().trim().is_empty())
                    .ok_or(ConfigError::MissingKey)?;
                decode_key(raw.expose_secret()).map_err(ConfigError::InvalidKey)?
            }
        };
        Ok(Self {
            secret_key,
            cache_dir: args.db_path.with_file_name("attachments"),
            cache_limit: args.cache_mb.saturating_mul(1024 * 1024),
            search_dir: args.db_path.with_file_name("search"),
            attachment_text: Readable::new(&args.attachment_text),
            db_path: args.db_path,
            bind: SocketAddr::new(args.address, args.port),
            trusted_proxies: resolve_proxies(&args.trusted_proxies, read_routes)?,
            public_origin: args.public_origin,
            // `cfg!` is a compile-time constant: release builds never use this setting.
            dev_user: if cfg!(debug_assertions) {
                args.dev_user
                    .map(|user| user.trim().to_owned())
                    .filter(|user| !user.is_empty())
            } else {
                None
            },
        })
    }

    /// Completes the parsed flags with the secret key, and looks up `gateway` in the
    /// trusted proxies.
    ///
    /// # Arguments
    ///
    /// * `args` - The command line, already completed from the environment by clap
    ///
    /// # Errors
    ///
    /// Returns `ConfigError` if the key is missing, unreadable or not 32 bytes of base64,
    /// or if the trusted proxies name `gateway` and there is no default route.
    pub fn from_args(args: Args) -> Result<Self, ConfigError> {
        let key_variable = env::var(SECRET_KEY).ok().map(SecretString::from);
        Self::build(args, key_variable, || fs::read_to_string(ROUTE_TABLE))
    }
}

/// Settings for tests: proxies in 10.0.0.0/8, origin `https://mail.example.com`.
#[cfg(test)]
pub fn test_config() -> Config {
    Config {
        secret_key: SecretBox::new(Box::new([0; KEY_LEN])),
        db_path: PathBuf::from(":memory:"),
        cache_dir: PathBuf::from("attachments"),
        cache_limit: 1024 * 1024,
        search_dir: PathBuf::from("search"),
        attachment_text: Readable::default(),
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        trusted_proxies: vec!["10.0.0.0/8".parse().expect("valid CIDR")],
        public_origin: "https://mail.example.com".to_owned(),
        dev_user: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0, 1, ..., 31 in base64.
    const KEY_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    /// Parses a command line that has the required flags, plus `extra`. The required flags
    /// are given explicitly, so variables in the test's environment cannot interfere.
    fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
        let mut line = vec![
            "rsmail",
            "--trusted-proxies",
            "172.18.0.0/16",
            "--public-url",
            "https://mail.example.com",
        ];
        line.extend_from_slice(extra);
        Args::try_parse_from(line)
    }

    /// A container's routing table: the default route through 172.18.0.1, and the local
    /// network.
    const ROUTES: &str = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t010012AC\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t000012AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
";

    fn config(extra: &[&str], key: Option<&str>) -> Result<Config, ConfigError> {
        let args = parse(extra).expect("valid command line");
        let key = key.map(|key| SecretString::from(key.to_owned()));
        Config::build(args, key, || Ok(ROUTES.to_owned()))
    }

    /// Resolves the trusted proxies in `list` against the routing table `routes`.
    fn proxies(list: &str, routes: io::Result<&str>) -> Result<Vec<String>, ConfigError> {
        let written: Vec<Proxy> = list
            .split(',')
            .map(|entry| parse_proxy(entry).expect("valid entry"))
            .collect();
        let nets = resolve_proxies(&written, || routes.map(str::to_owned))?;
        Ok(nets.iter().map(IpNet::to_string).collect())
    }

    /// Writes `content` to a file of its own in the temporary directory.
    fn temp_file(name: &str, content: &str) -> PathBuf {
        let path = env::temp_dir().join(format!("rsmail-test-{}-{name}", std::process::id()));
        fs::write(&path, content).expect("temporary file written");
        path
    }

    #[test]
    fn the_flags_are_well_formed() {
        // clap's own consistency check of the definitions (duplicate flags and the like).
        Args::command().debug_assert();
    }

    #[test]
    fn flags_take_values_and_fill_in_defaults() {
        let defaults = config(&[], Some(KEY_B64)).expect("valid");
        let custom = config(
            &[
                "-a",
                "[::]",
                "--port=9000",
                "--db",
                "data/x.db",
                "--cache-mb",
                "5",
            ],
            Some(KEY_B64),
        )
        .expect("valid");

        assert_eq!(defaults.secret_key.expose_secret()[31], 31);
        assert_eq!(defaults.db_path, PathBuf::from("/data/rsmail.db"));
        assert_eq!(defaults.bind.to_string(), "0.0.0.0:8080");
        assert_eq!(defaults.public_origin, "https://mail.example.com");
        assert_eq!(defaults.cache_dir, PathBuf::from("/data/attachments"));
        assert_eq!(defaults.search_dir, PathBuf::from("/data/search"));
        assert_eq!(defaults.cache_limit, 1024 * 1024 * 1024);
        assert_eq!(custom.bind.to_string(), "[::]:9000");
        assert_eq!(custom.db_path, PathBuf::from("data/x.db"));
        assert_eq!(custom.cache_dir, PathBuf::from("data/attachments"));
        assert_eq!(custom.search_dir, PathBuf::from("data/search"));
        assert_eq!(custom.cache_limit, 5 * 1024 * 1024);
    }

    #[test]
    fn bad_values_are_refused_by_the_parser() {
        assert!(parse(&["-p", "0"]).is_err());
        assert!(parse(&["--address", "localhost"]).is_err());
        assert!(parse(&["--trusted-proxies", "proxy"]).is_err());
        assert!(parse(&["--trusted-proxies", " , "]).is_err());
        assert!(parse(&["--public-url", "mail.example.com"]).is_err());
        assert!(Args::try_parse_from(["rsmail", "--public-url", "https://x.example"]).is_err());
    }

    #[test]
    fn proxies_accept_cidrs_and_bare_addresses() {
        let args = Args::try_parse_from([
            "rsmail",
            "--trusted-proxies",
            "10.0.0.0/8, 127.0.0.1,::1",
            "--public-url",
            "https://mail.example.com",
        ])
        .expect("valid command line");

        let config = Config::build(args, Some(SecretString::from(KEY_B64)), || {
            Ok(ROUTES.to_owned())
        })
        .expect("valid");

        let proxies: Vec<String> = config
            .trusted_proxies
            .iter()
            .map(IpNet::to_string)
            .collect();
        assert_eq!(proxies, ["10.0.0.0/8", "127.0.0.1/32", "::1/128"]);
    }

    #[test]
    fn gateway_is_the_default_route() {
        let resolved = proxies("10.0.0.0/8, Gateway", Ok(ROUTES));
        let unread = proxies(
            "127.0.0.1",
            Err(io::Error::other("the table is read only for `gateway`")),
        );

        assert_eq!(
            resolved.expect("has a default route"),
            ["10.0.0.0/8", "172.18.0.1/32"]
        );
        assert_eq!(unread.expect("no gateway wanted"), ["127.0.0.1/32"]);
    }

    #[test]
    fn gateway_without_a_default_route_is_an_error() {
        let header_and_local_network: String = ROUTES
            .lines()
            .enumerate()
            .filter(|(number, _)| *number != 1)
            .map(|(_, line)| format!("{line}\n"))
            .collect();

        let no_route = proxies("gateway", Ok(&header_and_local_network));
        let no_table = proxies("gateway", Err(io::Error::from(io::ErrorKind::NotFound)));

        assert!(
            matches!(no_route, Err(ConfigError::Gateway(ref reason)) if reason.contains("no default route")),
            "{no_route:?}"
        );
        assert!(
            matches!(no_table, Err(ConfigError::Gateway(ref reason)) if reason.contains(ROUTE_TABLE)),
            "{no_table:?}"
        );
    }

    #[test]
    fn route_addresses_read_as_the_kernel_prints_them() {
        // The kernel prints the bytes 172.18.0.1 as one native integer: little-endian
        // machines (x86, arm64) show them reversed.
        let printed = format!("{:08X}", u32::from_ne_bytes([172, 18, 0, 1]));

        assert_eq!(route_address(&printed), Some(Ipv4Addr::new(172, 18, 0, 1)));
        assert_eq!(route_address("nothex"), None);
    }

    #[test]
    fn public_url_is_reduced_to_its_origin() {
        assert_eq!(
            parse_origin("HTTPS://Mail.Example.com:8443/inbox/"),
            Ok("https://mail.example.com:8443".to_owned())
        );
        assert!(parse_origin("mail.example.com").is_err());
        assert!(parse_origin("ftp://mail.example.com").is_err());
        assert!(parse_origin("https:///path").is_err());
    }

    #[test]
    fn the_key_variable_must_be_set_and_32_bytes() {
        assert_eq!(
            config(&[], Some("  ")).expect_err("empty key"),
            ConfigError::MissingKey
        );
        assert!(matches!(
            config(&[], Some("c2hvcnQ=")),
            Err(ConfigError::InvalidKey(_))
        ));
    }

    #[test]
    fn a_key_file_replaces_the_variable() {
        let path = temp_file("good", &format!("{KEY_B64}\n"));
        let flag = path.to_string_lossy().into_owned();
        let reversed = "Hx4dHBsaGRgXFhUUExIREA8ODQwLCgkIBwYFBAMCAQA=";

        let over_variable = config(&["--key-file", &flag], Some(reversed));
        let file_only = config(&["-k", &flag], None);
        fs::remove_file(&path).expect("temporary file removed");

        assert_eq!(
            over_variable.expect("valid").secret_key.expose_secret()[31],
            31
        );
        assert_eq!(file_only.expect("valid").secret_key.expose_secret()[0], 0);
    }

    #[test]
    fn a_bad_key_file_is_reported_without_its_content() {
        let short = temp_file("short", "c2hvcnQ=");
        let short_flag = short.to_string_lossy().into_owned();
        let missing = env::temp_dir().join("rsmail-test-no-such-key");
        let missing_flag = missing.to_string_lossy().into_owned();

        let bad = config(&["-k", &short_flag], None);
        let absent = config(&["-k", &missing_flag], None);
        fs::remove_file(&short).expect("temporary file removed");

        let bad = bad.expect_err("short key");
        assert!(matches!(bad, ConfigError::KeyFile { .. }), "{bad}");
        assert!(!bad.to_string().contains("c2hvcnQ"), "{bad}");
        assert!(
            matches!(absent, Err(ConfigError::KeyFile { ref path, .. }) if path.contains("no-such-key"))
        );
    }

    #[test]
    fn dev_user_is_read_in_debug_builds() {
        let config = config(&["--dev-user", " joe "], Some(KEY_B64)).expect("valid");

        let expected = cfg!(debug_assertions).then(|| "joe".to_owned());
        assert_eq!(config.dev_user, expected);
    }
}
