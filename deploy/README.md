# Deploying rsmail

rsmail runs as one container on the Docker host that runs nginx and Authelia. nginx
signs users in through Authelia and passes the user name in the `Remote-User` header;
rsmail accepts connections only from nginx, so that header cannot be forged.

## The image

`ghcr.io/uintptr/rsmail:latest` is the latest release; `:0.1.0` pins one, and `:0.1`
follows its patch releases. A release is a push to `main` that changes the `version` in
`Cargo.toml`: GitHub Actions (`.github/workflows/ci.yml`) then checks formatting, clippy
and the tests, publishes the image and tags the commit `v0.1.0`. Pushes that leave the
version alone are only checked. It is built for linux/arm64 only for now (linux/amd64
is commented out in the workflow and can come back), on a runner of that kind.

The image holds the binary and nothing else: no configuration, no secrets. They reach
the container when it starts.

## First start

1. On the server, make a folder (for example `/opt/rsmail`) owned by the user rsmail
   should run as (yours, or a dedicated account), and copy
   [`compose.yaml`](compose.yaml) into it. Everything rsmail keeps stays in this folder.
2. In that folder, as that user:

   ```
   mkdir data
   cat > .env <<EOF
   RSMAIL_PUBLIC_URL=https://mail.example.com
   RSMAIL_USER=$(id -u):$(id -g)
   EOF
   (umask 077; openssl rand -base64 32 > secret_key)
   ```

   - `data/` gets the database and the downloaded attachments. Make it before the first
     start: Docker would create a missing one owned by root, and rsmail would stop with
     "creating /data/attachments: Permission denied".
   - `RSMAIL_USER` is who rsmail runs as, so its files are yours: no sudo, and they can
     be copied as they are.
   - `secret_key` encrypts the stored mail passwords. Keep a copy somewhere safe, such as
     a password manager. Without it, the stored passwords cannot be decrypted and every
     account has to be entered again.

3. Start it:

   ```
   docker compose up -d
   docker compose logs -f     # ends with "listening on 0.0.0.0:8080"
   ```

4. In nginx, point the site at `http://127.0.0.1:8080`, keeping your Authelia snippets.
   [`nginx.conf`](nginx.conf) shows what rsmail needs: the `Remote-User` header, the
   WebSocket headers for live updates, and `client_max_body_size` for attachments (nginx
   refuses uploads over 1 MB by default). Then reload nginx.
5. Open the public URL, sign in through Authelia, and add your mail accounts.

Port 8080 on the host is taken? Set `RSMAIL_HOST_PORT` in `.env` and change nginx's
`proxy_pass` to match.

## Settings

Every setting is a variable in `.env` (see the Configuration table in
[DESIGN.md](../DESIGN.md)), passed on by `compose.yaml`: `RSMAIL_CACHE_MB` limits the
attachment cache (default 1024 MiB), and `RSMAIL_ATTACHMENT_TEXT` picks the attachments
whose text is searched (default `pdf,text`; also `office`, `opendocument`, or `none`). For
debug logs, add
`RUST_LOG: info,rsmail=debug,html5ever=error` under `environment`.

## When mail stops arriving

```
docker compose logs -t --since 6h rsmail | grep -E "WARN|ERROR|IMAP|SMTP|works again"
```

A line such as this one says what went wrong:

```
WARN no answer from the IMAP server account=AccountId(1) purpose=work connection=7 open=2 age=61.6s step="LOGIN" waited=61.3s received=0
```

`step` is what the mail server left unanswered. If that is `LOGIN` again and again while
another mail app works, the server may limit how many connections an account can have:
`open` counts those of this rsmail, and every other mail app and rsmail adds its own. A
line with `works again` marks the end of the trouble.

If `step` is `the TLS handshake`, the server accepted the connection and then said nothing,
before rsmail told it which account it is for. rsmail tries again on a new connection by
itself. The line before it in the log says where to look: `what was sent does not reach the
server` is a problem of the network in between, and `the server received what was sent, and
says nothing` one of the mail server.

## Updating

```
docker compose pull
docker compose up -d
```

Database migrations run at startup. Take a backup before updating.

## Backups

Everything is in the folder: `data/` (the database, and downloaded attachments, which can
always be downloaded again), `secret_key`, `.env` and `compose.yaml`. Copy `data/` while
rsmail is stopped, so the database and its `-wal` file are copied as one:

```
docker compose stop
cp -a data "backup-$(date +%F)"
docker compose start
```

With `sqlite3` installed on the host, `sqlite3 data/rsmail.db ".backup rsmail.db.bak"`
copies the database without stopping rsmail.

Back up `secret_key` as well. The database is of no use without it.

## Security

- Only nginx reaches rsmail: the port is published on the loopback address, and rsmail
  accepts connections only from its network's gateway (the host), which is where nginx's
  connections come from. Docker picks the network's addresses; rsmail looks the gateway
  up when it starts (`RSMAIL_TRUSTED_PROXIES=gateway`, the startup log shows it).
  Anything else is refused and logged ("the peer is not in RSMAIL_TRUSTED_PROXIES").
  Programs running on the host itself can also reach the port, so the host has to be
  trusted.
- nginx must always set `Remote-User` itself (`proxy_set_header`), so a browser can never
  supply it.
- rsmail runs as the unprivileged user in `RSMAIL_USER`. For troubleshooting, the image
  has a shell: `docker compose exec rsmail bash`.
