# rsmail

![The rsmail logo typing itself out as "realsnappymail!" when hovered](docs/images/brand.gif)

rsmail (*real snappy mail*) is a fast webmail client for **self-hosting and home labs**.
You run it on your own server, next to the reverse proxy and single sign-on you already
have. Each account's mail stays with its provider (any IMAP and SMTP server, Gmail
included), while rsmail keeps a local copy in SQLite and syncs it in the background, so
the page never waits on the mail server.

It is written in Rust, runs as a single container, and keeps everything in one folder:
a SQLite database, the attachment cache and an encryption key.

![The inbox: folders, a compact message list, and a message open in the reader](docs/images/inbox.png)

![Searching as you type: the list narrows with each key, and two of the three matches for "invoice" are inside PDF attachments](docs/images/search.gif)

## Features

- **Fast.** Every view is served from the local copy. Opening a folder or a message
  never waits on IMAP.
- **Search as you type**, across all folders or just the open one, from an index the
  server keeps up to date in the background. Subjects, senders, recipients, bodies,
  attachment names and the text inside PDFs and other attachments are searched, the
  best matches come first, matched words are marked, and a small typo still finds the
  message.
- **Mail arrives on its own.** The server syncs all accounts all the time, with IMAP IDLE
  where the server supports it. New mail shows up in open tabs at once, and can raise a
  browser notification or a push through [ntfy](https://ntfy.sh) (tapping it opens
  rsmail, Apple Mail or the Gmail app). On Android, a push goes away once its mail is
  read. Each account has its own notification settings.
- **Several accounts per person**, stored on the server with their passwords encrypted,
  and a quick switcher between them. Each signed-in user sees only their own accounts.
- **Writing in Markdown**, sent as plain text and HTML, with the browser's own spell
  checker. Replies quote the original, drafts are saved as you write, and attachments
  are uploaded as they are added. Each account has its own name and signature.
- **Safe reading.** HTML mail is shown in a sandboxed frame with no scripts. Remote images
  stay blocked until you ask, or come from senders you trust. Deep quotes collapse.
- **At home on a phone**: swipe a message to delete it or mark it read, Back goes back
  instead of leaving, and wide newsletters fit the screen.
- **Mail rules.** File new mail in a folder as it arrives, by sender, recipient or subject,
  marked read or not, with or without a notification. Make a rule from the message you
  are reading. rsmail applies them itself, so they work with any IMAP server.
- **One-click unsubscribe** from mailing lists that offer it, or by the mail they ask for,
  sent for you. rsmail remembers which senders you asked.
- **The usual mail work:** folders, archive, delete, move (or drag a message onto a
  folder), star, mark read or unread, mark a whole folder read, empty Trash and Junk,
  create, rename and delete folders, and keyboard shortcuts (`r` reply, `a` reply all,
  `f` forward, `e` archive, `#` delete, `s` star, `u` read or unread, `c` new message).
  rsmail can also handle `mailto:` links, and shows how full the mailbox is when the
  server says.
- **Your layout:** reader beside the list, below it or full width; resizable panes; a
  compact list, or one with previews; light and dark themes; and a phone layout with one
  pane at a time.

![Replying in Markdown, in the dark theme](docs/images/compose-dark.png)

![On a phone: the message list and the folders](docs/images/phone.png)

## Is it for you?

rsmail is made for a home lab or a small self-hosted setup: a household, a few friends, a
small team. It expects:

- **A Docker host.** The published image is `ghcr.io/uintptr/rsmail`, built for
  linux/arm64 for now. On other platforms, build it from source (below).
- **A reverse proxy that signs users in.** rsmail has no login page of its own. The proxy
  (nginx with [Authelia](https://www.authelia.com), for example) authenticates each
  request and passes the user name in the `Remote-User` header. rsmail accepts
  connections only from the proxy, so the header cannot be forged.
- **Mail accounts with IMAP and SMTP.** Gmail works with an
  [app password](https://myaccount.google.com/apppasswords); OAuth2 is not supported.

Not there yet: conversation threads, a unified inbox across accounts, and OAuth2.

## Getting started

In a folder on the server (for example `/opt/rsmail`), as the user rsmail should run as:

```sh
curl -O https://raw.githubusercontent.com/uintptr/rsmail/main/deploy/compose.yaml
mkdir data
cat > .env <<EOF
RSMAIL_PUBLIC_URL=https://mail.example.com
RSMAIL_USER=$(id -u):$(id -g)
EOF
(umask 077; openssl rand -base64 32 > secret_key)
docker compose up -d
```

Then point your reverse proxy at `http://127.0.0.1:8080`, behind its sign-in, passing
`Remote-User` and the WebSocket headers for live updates. [deploy/nginx.conf](deploy/nginx.conf)
shows what nginx needs. Open the public URL, sign in, and add your mail accounts.

Keep a copy of `secret_key` somewhere safe: it encrypts the stored mail passwords, and the
database is of no use without it. [deploy/README.md](deploy/README.md) covers the details:
updating, backups, other proxy setups and the security model.

## Configuration

Settings are environment variables (or command-line flags), read from the container or
from `.env`. The ones that matter most:

| Variable | Purpose |
|---|---|
| `RSMAIL_PUBLIC_URL` | The address users open, such as `https://mail.example.com`. Required. |
| `RSMAIL_TRUSTED_PROXIES` | Addresses allowed to connect and name the user. The compose file sets `gateway`, the Docker host. |
| `RSMAIL_SECRET_KEY_FILE` | The key that encrypts mail passwords (the compose file passes `secret_key` as a Docker secret). |
| `RSMAIL_CACHE_MB` | Disk space for downloaded attachments, default 1024 MiB. |
| `RSMAIL_ATTACHMENT_TEXT` | Attachments whose text is downloaded in the background and searched: `pdf`, `text` (plain text, CSV, HTML, invitations, attached emails), `office`, `opendocument`, comma-separated, or `none`. Default `pdf,text`. |

The full list is in [DESIGN.md](DESIGN.md#configuration), and `rsmail --help` prints it
too. Everything else is set in the app: layout, trusted senders and so on per user in
Settings, rules and notifications per account.

## Building from source

With a recent Rust toolchain:

```sh
cargo build --release      # the binary is target/release/rsmail
cargo test
node --test tests/app.test.js   # the page's script; needs Node
```

To try it on your own computer without a proxy, use a debug build and name a user to
act as (`RSMAIL_DEV_USER` works in debug builds only):

```sh
mkdir -p data
cat > .env <<EOF
RSMAIL_SECRET_KEY=$(openssl rand -base64 32)
RSMAIL_DB_PATH=./data/rsmail.db
RSMAIL_TRUSTED_PROXIES=127.0.0.1
RSMAIL_PUBLIC_URL=http://localhost:8080
RSMAIL_DEV_USER=me
EOF
cargo run
```

Then open http://localhost:8080.

## How it works

One process and one SQLite file (WAL mode). Request threads only read the database and
queue jobs; background threads do all the network work: a watcher per account waits for
new mail with IDLE, and a worker per account syncs, downloads attachments, sends mail
and applies flags and moves. An indexer thread keeps a [tantivy](https://github.com/quickwit-oss/tantivy)
search index next to the database in step with it. A WebSocket carries live updates to
the open tabs.

The code is synchronous Rust (`rouille`, `rusqlite`, `imap`, `lettre`, `ureq`), and the
page is plain JavaScript with [Pico CSS](https://picocss.com), with no build step; the
static files are compiled into the binary. [DESIGN.md](DESIGN.md) has the architecture,
the sync rules and the decisions behind them, and [CLAUDE_RUST.md](CLAUDE_RUST.md) the
code rules. CI checks `cargo fmt`, `cargo clippy -D warnings` and the tests on every
push, and a change to the version in `Cargo.toml` publishes a new image and its release
notes.
