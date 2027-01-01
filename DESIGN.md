# rsmail design

rsmail is a self-hosted webmail client written in Rust. It replaces SnappyMail and keeps
what works there: multiple accounts, stored on the server, with a quick account switcher.
It fixes three things:

1. **Slow UI.** The browser never waits on IMAP. Every view is served from a local SQLite
   copy of the mail.
2. **No spell check.** The compose box is a plain `<textarea spellcheck="true">`, so the
   browser's own spell checker works.
3. **Mail arrives late.** The server syncs every account in the background all the time,
   using IMAP IDLE where the server supports it. New mail is pushed to open tabs, to
   browser notifications and to ntfy.

Code rules are in `CLAUDE_RUST.md`: synchronous code only, `rouille`, `rusqlite`, `imap`,
`lettre`, `ureq`, and Pico CSS with vanilla JS.

## Decisions

| Topic | Decision |
|---|---|
| Providers | Gmail with an app password, plus other hosted IMAP such as Hushmail. No OAuth2 in v1. |
| Sign-in | Authelia forward auth. rsmail trusts the `Remote-User` header from the proxy. |
| Users | Mail accounts belong to an Authelia username, so each person sees only their own. |
| Mail passwords | Encrypted with a key from `.env`, so background sync runs even after a restart. |
| Compose | Markdown, sent as `multipart/alternative` (plain text plus HTML made by `pulldown-cmark`). |
| Spell check | The browser's built-in spell checker on the compose textarea. |
| New-mail alerts | Live update in the open tab, browser notifications, and ntfy push. |
| Local copy | All headers and all message text. Attachments are downloaded when opened; for search, the text inside PDF and text attachments is read in the background (its own daily allowance), and only the text is kept. |
| Account UI | One account at a time, with a SnappyMail-style switcher. No unified inbox in v1. |
| Not in v1 | Unified inbox, conversation threads, send-as aliases, address autocomplete, OAuth2. |

## Architecture

There is one process and one SQLite file. Request threads only read SQLite and add jobs to
a queue. All network I/O happens on background threads.

```
browser --HTTPS--> reverse proxy + Authelia --HTTP--> rouille request threads
                                                          |  read SQLite, enqueue jobs,
                                                          |  hold WebSockets
                                                          v
          +-------------------- SQLite (WAL) --------------------+
          ^                          ^                            |
   watcher (per account)       worker (per account)          event bus --> WebSockets
   1 IMAP connection:          1 IMAP connection, kept        |
   IDLE on INBOX, or poll;     5 min after the last job:      +-> notifier thread --> ntfy
   queues Sync jobs            sync passes, checks; later
                               flags, move, send
```

### Threads

- **Request threads** (rouille). Handlers return `Result<Response, AppError>`. They never
  talk to IMAP, SMTP or ntfy. rouille's handlers and types run in rsmail's own short
  request loop (`server.rs`) instead of rouille's server, for one reason: the listening
  socket is made with Nagle's algorithm off (`TCP_NODELAY`, which accepted connections
  inherit). tiny_http, under rouille, writes a response in pieces of 1 KiB; with Nagle on,
  each piece waits for the client to acknowledge the previous one, which a client delays
  by up to 40 ms on a kept connection. Direct connections and proxies that keep
  connections to rsmail open (Caddy, Traefik, cloudflared) lost those 40 ms on every
  response over 1 KiB. The loop reads a request body whole (at most one upload, 25 MiB)
  before the handler runs, since rouille's request type can only be built that way; a
  WebSocket upgrade has no body to read.
- **Worker**, one per account (`jobs.rs`). It runs the account's durable `jobs` rows one at
  a time: connection checks, sync passes, flags, move (`UID MOVE` if the server has
  MOVE, otherwise COPY, STORE `\Deleted`, `UID EXPUNGE`), delete, filing what the mail
  rules matched (`File`, below), creating, renaming and deleting folders (`CreateFolder`,
  `RenameFolder`, `DeleteFolder`, below), downloads of
  attachments and inline images (`FetchParts`), a message's whole header block
  (`FetchHeaders`), re-reading old messages (`Refresh`), unsubscribing from a list
  (`Unsubscribe`, below), sending (`Send`), copying drafts to the Drafts folder (`SaveDraft`,
  `DeleteDraftCopy`), and reading the text inside attachments for search
  (`ReadAttachments`, below). A job can wait for a time (`jobs.run_at`): the worker sleeps until
  the first one is due. Its IMAP session is kept between jobs and closed after 5 minutes
  without work. A kept session that fails is replaced once, at once. A
  connection check (it follows every save) closes the session, which may use an old
  password. After an IMAP failure is shown on the account, the next login that works queues
  another check, so a failure that has passed does not stay on screen.
- **Watcher**, one per account, with its own IMAP connection:
  1. Log in, queue a sync (mail may have arrived while it was away).
  2. IDLE on INBOX for up to 5 minutes. A change ends the IDLE at once; either way a Sync
     job is queued and the worker woken. The 5-minute rhythm also syncs the other folders,
     cheaply thanks to STATUS (below), and keeps NAT gateways from dropping the quiet
     connection.
  3. If the server lacks IDLE, log out and queue a sync every 2 minutes instead.
  4. If the connection breaks, reconnect with backoff (5 s doubling to 5 min). A refused
     login stops the watcher (retrying can get an account locked); saving the account
     starts a new one.
  5. Deleting the account drops the watcher's stop channel. A watcher blocked in IDLE
     notices at the end of that IDLE.
- **A server that says nothing** (`mail.rs`). Some connections are accepted and then get no
  answer at all, not even to the TLS handshake, while the next one works at once.
  - Until the server has begun to talk, rsmail waits 15 s rather than the usual 60 s, and
    then tries once more on a new connection. This covers the TLS handshake (IMAP) and
    everything up to EHLO (SMTP). Nothing after that is repeated here: a login can lock an
    account, and a message could go out twice.
  - A failed SMTP check runs again every 2 min until it passes, so the account does not go
    on showing a failure that has passed: unlike IMAP, nothing else uses SMTP until the
    user sends something. A refusal (a 5xx answer, such as a wrong password) is not
    repeated.
- **What the log says about IMAP** (`traced.rs`). Every IMAP connection keeps track of the
  command that is waiting for an answer, so a failure can be understood from the log at its
  default level:
  - No answer within the 60 s timeout (warn), an answer that took over 10 s to begin, and a
    connection the server closed or that broke (info). Each line has the account, what the
    connection is for (`watch`, `work` or `check`), its number and age, how many the
    account has open in this process, the command, how long it has waited and the bytes
    received since. Servers limit the connections per account, and some leave the extra
    ones without an answer: then `step` is `LOGIN`.
  - When the TLS handshake gets no answer, whether the server received what was sent, from
    `/proc/self/net/tcp` (warn): that tells packets lost on the way from a server that
    ignores the connection.
  - The error itself, which the page shows too, names the command.
  - A connection check that passed or failed, a kept session that had to be replaced, and
    when syncing or watching works again, after how long and how many failures.
  - With `rsmail=trace`, every command with the time until the next one.
  - Commands are logged by name, from a fixed list, never with their arguments: those hold
    the password, folder names and addresses.
- **Notifier**. One thread receives new-mail notices over a channel and posts each to the
  account's ntfy topic with `ureq` (10 s timeout), so a slow ntfy server never holds up a
  sync.
  - A push that fails for a reason that may pass is tried again after 5 s, 30 s, 2 min
    and 10 min, then dropped: news of mail from a quarter of an hour ago is mostly noise.
    Reasons that may pass: ntfy unreachable or timing out, a connection cut short, a 5xx,
    or 429 (rate limit). Anything else, such as a refused topic or token (another 4xx),
    fails the same way every time, so it is logged and dropped at once.
  - When a push to a user succeeds, that user's pushes waiting for the same ntfy server go
    at once instead of at their own time, for all their accounts: it is back.
  - A waiting push goes out only if its account is still the same user's: SQLite gives the
    id of a deleted account to a later one, which may be another user's.
  - The waiting pushes live in memory (at most 100), so a restart forgets them. A test
    push from the notifications dialog is never retried: its error shows in the dialog.
  - **Removing pushes.** Unless the account turns it off (`ntfy_clear`), a push goes from
    the phone once none of its messages is news any more: each was read, archived, moved or
    deleted, here or in another mail app.
    - A push goes out with a random ID (ntfy's `sequence_id`), and `pushes` and
      `push_messages` remember which messages it is about. If they cannot be written, the
      push goes out without, and stays on the phone.
    - A message is news while an unread copy of it is in the folder it belongs in: the
      inbox, or the folder a rule filed it in. This is looked up after a change in rsmail
      and after every sync pass, not tracked by triggers: a sync drops and links the rows
      of a message in any order. A folder that is not completely synced (no
      `server_status`) proves nothing, so its messages stay news until it is. A message
      that was downloaded anew is found by its Message-ID.
    - A push with mail that a rule marks read always stays: nothing tells whether the user
      has seen it. So does one with filed mail that has no Message-ID, since its copy in
      the new folder cannot be told.
    - For each push that is over, the notifier sends `DELETE /<topic>/<ID>`, ten at a time
      with a minute in between: ntfy allows an address 60 requests at once and then 12 a
      minute, and new mail must get through. A removal counts as a message for the daily
      limit of a public server.
    - A removal that fails is tried again like a push, a refused token included, since the
      user may save a new one. When the tries run out, or after a restart, the next change
      starts again. If ntfy does not know the request (404 or 405, before 2.16), the push is
      forgotten.
    - A waiting push whose mail was read meanwhile does not go out at all.
    - Pushes are forgotten after 30 days, when ntfy's Android app deletes them by itself.
      One that went to another server or topic than the account's present one stays.
    - ntfy's Android app (1.22.2) and web page remove the push. Its iPhone app (1.9) shows a
      blank line instead, hence the switch.
  - Every push logs one line at info or warn: sent (with the ntfy server, never the topic,
    which is all it takes to read the pushes), off for the account, too late since its mail
    was read, failed and tried again in N, or dropped. Removals are logged the same way,
    with how many went. A sync that stores new inbox mail logs how many messages
    came, how many are news, and how many were already read on arrival (no push for
    those); after a first sync, that it is not news. No sender or subject is logged.

- **Search indexer**. One thread keeps the search index (below) in step with SQLite.
  Triggers add a row to `search_queue` whenever a message's searched text changes, it
  moves between folders, gains an attachment or is deleted. Every 250 ms the thread
  takes up to 2000 queued rows, writes their entries again (or deletes them), commits,
  and deletes the rows it handled: a crash in between only means doing them again. A
  failure is retried after 30 s. Flag changes queue nothing, since the index holds no
  flags.

Each account uses at most 2 IMAP connections, which keeps it under provider limits
(Gmail allows 15 per account).

### Sync rules

- Folders are tracked by `UIDVALIDITY`. If it changes, the local copy of that folder is
  dropped and synced again.
- A sync pass (`sync.rs`) runs over every folder: INBOX first, then the others, with All
  Mail, Junk and Trash last. Each folder records `synced_uid`: every message up to that
  UID is stored.
- New messages: `UID SEARCH UID <synced_uid+1>:*`, minus the UIDs already stored, newest
  first. At most 2,000 per folder per pass, in batches of 100, so recent mail in every
  folder appears before a long backfill ends; while a backlog remains the worker queues
  another pass. Each batch fetches `UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE
  BODY.PEEK[HEADER]`, then only the text parts (`BODY.PEEK[n]`, one command per part
  layout). A MIME header rebuilt from BODYSTRUCTURE's type, charset and transfer encoding
  lets `mail-parser` decode each part. Parts over 2 MiB and attachments are not
  downloaded during sync. Each part's Content-ID is kept; an image whose Content-ID the
  HTML uses (`<img src="cid:...">`, or a `background`) is marked inline: it is shown in
  the body, not listed as a file, and doesn't count for the list's paperclip.
- A batch whose answer cannot be parsed is split until the bad message is isolated; that
  message is skipped, so one malformed message cannot stall a folder.
- Unchanged folders are skipped. Each pass first sends `STATUS (MESSAGES UIDNEXT
  UIDVALIDITY UNSEEN [HIGHESTMODSEQ])`. If the answer equals the one stored before the
  last complete sync, the folder is not opened. Without CONDSTORE, STATUS cannot reveal a
  star or a reply mark, so such a folder is still checked every 15 minutes.
- Flags changed and messages deleted elsewhere:
  - With CONDSTORE (enabled with `ENABLE CONDSTORE` when offered), the pass fetches
    `UID FETCH 1:<highest stored UID> (UID FLAGS) (CHANGEDSINCE <stored modseq>)` and
    applies only those. CHANGEDSINCE does not report expunges, so when more messages are
    stored than the folder can still hold (by EXAMINE's count), `UID SEARCH ALL` finds
    which are gone. A full check every 6 hours catches the rare case the count hides.
  - Without it, the pass fetches `UID FETCH 1:<highest stored UID> (UID FLAGS)` and
    applies the differences; a stored UID missing from the answer was expunged.
- New mail: unread messages stored in an inbox with a UID above the previous pass's
  `synced_uid` are announced (not on the first sync, nor after a UIDVALIDITY reset). The
  worker sends a `new_mail` live event to the owner's tabs and a notice to the notifier.
- Gmail (`X-GM-EXT-1`): every label appears as a folder and All Mail holds everything,
  so one message shows up in several folders. A message is stored once per account, keyed
  by its Message-ID header (the `imap` crate does not expose `X-GM-MSGID`); folder
  membership is stored separately, and a message already stored is linked, not downloaded
  again. Mail sent through Gmail's SMTP is saved to Sent automatically, so rsmail does not
  APPEND it again.
- Quota: after each successful pass, a server with QUOTA is asked `GETQUOTAROOT INBOX`.
  The first root with a STORAGE limit (counted in KiB) is stored on the account in
  bytes; a server without QUOTA, without a storage limit, or answering NO stores none. A
  `quota_changed` event goes out only when the stored quota changed. A failure here is
  logged and the sync still counts as done.
- Folder roles come from SPECIAL-USE attributes; servers without them get roles from
  common names ("Sent", "Spam", ...) at the top level or under INBOX. Folder names are
  decoded from modified UTF-7 for display. Special folders come first, each with the
  folders inside it nested under it (*2025* in Archive), then the others as a tree. INBOX
  is never shown as a parent: some servers keep every folder under it (`INBOX.Work`). A folder
  in one that is not shown (`folders.within`) says so in the form that moves it.
- Local changes are optimistic. SQLite is updated and a live event is sent at once, then
  the job runs.
- Writes. rsmail keeps every folder it opens read-only (EXAMINE), because the STATUS
  check CLOSEs the open folder first, and CLOSE on a read-write folder expunges: it would
  delete messages another client marked `\Deleted` but kept. A write SELECTs the folder,
  does its work, and EXAMINEs it again at once (also after a failure), which switches
  back without expunging.
  - *Flags* (`SetFlag`: `\Seen` or `\Flagged`) send `UID STORE <uid> +FLAGS.SILENT (...)`
    (or `-FLAGS`) in every folder that holds the message. A waiting job for the opposite
    state is dropped when a new one is queued, so the latest click wins.
  - *Mark all as read* (`SetFlags`) does the same for many messages: their UIDs are
    gathered by folder, and each folder gets one `UID STORE <set>` (ranges, as `1:40,52`).
    A job holds at most 500 messages, so a large folder becomes a few jobs rather than
    one IMAP command per message. Only the messages unread locally are sent, never `1:*`,
    so mail that arrives meanwhile stays unread.
  - *Move* (`Move`) uses `UID MOVE` when the server has MOVE. Otherwise it is `UID COPY`,
    then `\Deleted` on those UIDs, then `UID EXPUNGE` of those UIDs only, which needs
    UIDPLUS. Without UIDPLUS the moved originals stay flagged `\Deleted` rather than
    sending a plain EXPUNGE, which would also remove what other clients flagged.
  - *Delete* moves to Trash. In Trash itself, or on an account without one, it deletes
    for good (`Delete`: `\Deleted`, then `UID EXPUNGE` as above). An unread message put
    in Trash, by *Delete*, a drag or *Move to...*, is marked read on the way, so Trash
    does not count it as new: the `Move` job (`mark_read`) sets `\Seen` where the message
    still is, then moves it, and the move keeps the flag.
  - *Empty* (`Empty`) deletes for good, as `Delete` does, the UIDs Trash or Junk held
    when it was emptied: up to 500 per job, one `UID STORE` and `UID EXPUNGE` each.
  - Locally, a move or delete takes the message out of the folder at once but keeps the
    message row. After a move, the destination folder's sync finds the new UID and links
    it to that row by Message-ID, so nothing is downloaded again; a `Purge` job then
    deletes the row only if no folder took it.
  - A job that finishes such a change (`Move`, `Delete`, `Empty`, `File`) stays in the
    queue while it runs, unlike other jobs: if rsmail stops in the middle, the next start
    runs it again. Were it lost, the message would stay missing from its folder here, as
    a sync only looks for messages newer than those it knows. Running it twice does no
    harm: UIDs that already moved are gone.
  - A move whose destination folder has gone meanwhile fails, and the message is put back.
  - If a write fails for any reason (login, password, server), the local change is undone
    (a moved message is put back), the folder's stored STATUS and flag-check time are
    cleared, and a sync is queued: the full flag check that follows puts the local copy
    back in line with the server.

### Creating, renaming and deleting folders

The server decides (`folders.rs`): unlike flags and moves, these changes are not made here
first. The request is answered `202 Accepted`, the worker's job changes the server, and only
then the local copy. Each job reads the server's own list of folders before and after, since
the stored one may be behind.

- **Create** (`CreateFolder`). The name is what the user typed, encoded as modified UTF-7,
  after its parent's name and the parent's delimiter. A name with the delimiter in it is
  refused, rather than creating two folders.
- **The top level** is `INBOX.` on servers that keep every folder under INBOX. Their NAMESPACE
  answer would say so, but the `imap` crate cannot read it, and a list with nothing at the top
  level proves nothing: Gmail's own folders are all in `[Gmail]`. So the plain name is asked for
  first, and the one under INBOX if the server refuses that (`Target`).
- **Rename** (`RenameFolder`) also moves a folder into another, or to the top level: to IMAP
  both are a new name. The folders inside it come along. Their rows keep their ids, so the
  messages are not downloaded again, and the rules that file mail in them follow. A server may
  spell the name in its own way: then the folder is the one its list did not have before.
- **Delete** (`DeleteFolder`). An IMAP DELETE destroys the messages in the folder, so they
  are first moved to Trash, with any that arrive meanwhile, and marked read there once the
  folder is gone. If a move or the DELETE is refused, they are moved back, still unread; when
  that cannot be done the user is told that some may be in Trash. Without a Trash, only an
  empty folder can be deleted. The same goes for a server with neither MOVE nor UIDPLUS: it
  keeps a copy of what is moved out, so messages moved back would be there twice. Where folders
  are labels (Gmail, by its `X-GM-EXT-1` capability) the messages stay in All Mail and nothing
  is moved. A folder with others inside it is refused: they go first, one by one.
- **Messages of a folder being deleted** can be neither moved nor starred until it is gone, since
  that would run after they went to Trash. Wherever they end up, the next sync links them by
  Message-ID. One pass links at most 2,000, so the purge that follows waits until no sync is
  queued: a big folder is not downloaded again.
- **Special folders** (INBOX, Sent, Trash, ...) can be neither renamed nor deleted, nor can a
  folder be renamed that holds one. Where the server does not mark the special folder, its role
  goes to the folder with the best name for it (*Trash* before *Bin*), so a name as good as that
  of the folder that has the role is refused.
- Created and renamed folders are subscribed, and the old names unsubscribed, as other apps
  may list only subscribed folders.
- **Interruptions.** Working out what to ask for, and that it can be, is a step of its own. The
  change itself can then be run again: what it finds done was its own doing. Renames and
  deletions stay in the queue while they run, as moves do, with what that first step found: the
  new name, or how many messages the folder held and the last UID in Trash before them. A job
  that stays keeps its place, so after a restart it runs before a sync that would take the
  renamed folder for a new one.
- **A lost server.** When the connection is lost on the way, the server may have made the change
  before that, so it is tried again (up to five times) as long as the server answers otherwise.
  When it does not, a rename or deletion waits for the next sync, which finishes it first; the
  user is told so. Other changes to folders wait for it too.
- **Ids.** A folder never gets the id of a deleted one (`folder_ids`), so a queued job or a tab
  that still shows the old folder cannot act on a new one.
- The outcome is a `folder_result` event, with the name the tab gave its request. A refusal
  that rsmail words itself (`Refusal`: a name already taken, say) is not logged as a failure,
  nor shown on the account.

### Mail rules

A rule files new mail in a folder as it arrives (`rules.rs`). rsmail applies the rules
itself instead of asking the server to (Sieve), so they work with any IMAP server; the
price is that they only run while rsmail does.

- **A rule** belongs to an account, since folders do. It has one to ten conditions, all of
  which must match, each comparing the sender, the recipients (To and Cc) or the subject
  with a text: *contains*, or *is exactly* (for people, one's name or address; for a
  subject, all of it). Upper and lower case are the same. It moves the message, and can
  mark it read. It never deletes for good, and never forwards.
- **The first match wins.** An account's rules (at most 100) are checked in their order,
  which the user sets.
- **When.** `store_batch` runs them in the transaction that stores a batch of the inbox's
  new messages. A match is taken out of the inbox there and then, and a `File` job queued
  to move it on the server, so it never shows in the inbox. Messages that go to the same
  folder in the same way share a job (up to 500): one `UID STORE` if they are to be marked
  read, one `UID MOVE`.
- **What counts as new.** Messages above `synced_uid` in the inbox: not the first sync,
  nor the first after the server renumbered the folder. And only messages rsmail had not
  stored yet, in any folder. That is how a message the user moves back to the inbox, here
  or in another app, stays there. It also means that a second copy delivered later under
  the same Message-ID (from a list and to the user directly) stays in the inbox.
- **Gmail** shows a new message in the inbox and in All Mail. If it arrives after a pass
  looked at the inbox but before it looked at All Mail, the next pass finds it stored
  already. The worker keeps such messages in memory from one pass to the next
  (`EarlyMail`), and the rules still see them.
- **Notifications.** Filed mail raises none, unless the rule says *Still notify me*. If a
  move fails, its messages go back to the inbox like any refused move, and are announced
  then: a rule can fail to file mail, but not hide it. It is not tried again.
- **A folder that goes.** A rule remembers its folder by name, not by id. When the folder
  is gone, the rule is paused and says so; if the folder comes back, it works again.
- **Trash** as a target always marks the mail read, as deleting it does.
- The log says how many messages were filed (`filed`), never what the rules look for.

### Data model (SQLite, WAL mode)

```
users           (id, username UNIQUE)                         -- from Remote-User
user_settings   (user_id, time_format, layout, list_density, min_font_px,
                 mark_read_delay, body_format, remote_images, quote_levels)
                                                       -- one row, for all accounts
trusted_senders (user_id, pattern)                     -- address or domain, lowercase
accounts        (id, user_id, label, email, display_name, signature, sort_order,
                 imap_host, imap_port, smtp_host, smtp_port, login, password_enc,
                 capabilities, last_error,
                 quota_used, quota_limit)    -- bytes, from QUOTA; NULL without one
notifications   (account_id, push, ntfy_url, ntfy_topic, ntfy_token_enc, ntfy_detail,
                 ntfy_open, ntfy_clear)      -- no row: pushes are off
pushes          (id, account_id, ntfy_url, ntfy_topic, made_at)
                                             -- those that may still show on a phone
push_messages   (push_id, message_id, header, folder_id)
                                             -- header: its Message-ID; folder_id: where
                                             -- it is news while unread, NULL on its way
folders         (id, account_id, name, display_name, depth, position, role,
                 uid_validity, synced_uid, total, unread, highest_modseq,
                 server_status, flags_checked_at,
                 within,           -- the folder it is in, if not shown there
                 color)            -- 'none', 'red', ...: known only here
folder_ids      (last)             -- the highest folder id ever given
messages        (id, account_id, message_id, date, subject, from_name, from_addr,
                 to_addrs, cc_addrs, reply_to, refs, snippet, text_body,
                 html_body (cleaned), has_attachments, size,
                 list_unsubscribe, one_click,  -- List-Unsubscribe; NULL if stored before
                 headers)        -- the whole header block, once the user asked for it
unsubscribes    (account_id, sender, asked_at)  -- senders asked to stop, PK (account_id, sender)
rules           (id, account_id, position, conditions (JSON), folder, folder_label,
                 mark_read, notify, enabled)   -- folder: its name on the server
folder_messages (folder_id, uid, message_id, date, flags)     -- PK (folder_id, uid)
attachments     (message_id, section, filename, mime_type, size, content_id, inline,
                 cache_key, cache_size, used_at,     -- cache_*: the downloaded copy
                 text, text_read_at)                 -- the text read for search
search_queue    (seq, message_id)     -- messages whose search entry must be rewritten
jobs            (id, account_id, payload, run_at) -- deleted once run; results go to their rows
drafts          (id, account_id, to_addrs, cc_addrs, bcc_addrs, subject, body (Markdown),
                 answering, in_reply_to, refs, saved_id, version, saved_version,
                 created_at, saved_at, state (editing | queued | sending), error)
draft_files     (id, draft_id, filename, mime_type, size, cache_key,
                 source_id, section)     -- an upload (cache_key) or a forwarded part
```

- Message lists use keyset pagination on `(date, message_id)`, 100 rows per page, walking
  the index `folder_messages(folder_id, date DESC, message_id DESC)`.
- A message no folder holds any more is deleted with its attachments and index entry.
- HTML is cleaned once, when the message is stored (`ammonia`), and served many times.
- Downloaded parts (attachments, inline images) live in `/data/attachments/<sha256>`:
  named by their content, so one sent with several messages is stored once, and written
  under another name, then renamed, so a reader never sees half a file. Past
  `RSMAIL_CACHE_MB`, the least recently used are forgotten; files nothing refers to (those
  of deleted messages too) are deleted after the next download that evicts, and at
  startup. A part over 100 MiB is not downloaded.
- `messages.refresh` marks messages stored before Content-IDs were kept (migration 5:
  those with HTML and attachments, whose `cid:` images the cleaner had removed). Opening
  one reads it again from the server (`Refresh` job) and replaces its bodies and parts.
- The schema version is tracked with `PRAGMA user_version`, and migrations run at startup.

### Search index

Search uses a [tantivy](https://github.com/quickwit-oss/tantivy) index in `search/` next to
the database. SQLite stays the only source of truth: the index can be deleted at any time
and is rebuilt from it at the next start.

- **What it holds.** One entry per message: its row id, every folder holding it, its date,
  and six searched fields, each worth more or less in the ranking: subject and sender
  (3), attachment names (2), recipients (1.5), body (1, its first MiB), and the text
  inside its attachments (1, the first MiB, below). It stores no text,
  only the words' postings, so it stays small: 72 MB for 200,000 messages (546 MB of
  text), built in 12 s. Words are lowercased, without accents, split on anything not a
  letter or a digit; words of 40 bytes or more (base64 and the like) are left out.
- **Version.** `search/rsmail-index-version` names the index's layout. When the code
  expects another (`INDEX_VERSION` changed), startup deletes the index, makes an empty
  one and queues every message; the indexer fills it while the app runs. The file is
  written only once every message is queued, so a start stopped before that makes the
  index again. A directory that holds neither an index nor that file is never deleted:
  startup fails instead.
- **Stopping.** rsmail can be stopped at any time, indexing or not. Each batch of the
  index is one tantivy commit, and its messages leave the queue only after it, so the
  next start goes on from where it stopped. An index that will not open is rebuilt.
- **Matching.** Every word must match, in any field. The last word, while it has no space
  after it, also matches as the start of a longer word, so results come as the user
  types. When nothing matches as typed, words of 4 letters or more also match words one
  typo away (an added, missing, wrong or swapped letter), and the list says *close
  matches*. At most 8 words count.
- **Order.** Results come newest first, 50 per page (`offset` for the next). When there
  are 8 or more, the first page starts with the 3 best matches, picked from the 20 best
  by BM25 score with a boost for recent mail (twice for today's, 1.5 times for last
  month's).
- **Scope.** All folders of the account but Trash and Junk, or only the open folder. A
  message in several folders (Gmail labels) is listed once, from the open folder if it
  is there, else not from All Mail if it can be helped.
- **`GET /api/search`** (`account`, `q`, optional `folder`, `open`, `offset`) answers the
  count, the top hits, the page, the next offset and whether typos were allowed. The
  rows come from SQLite, so a message deleted since it was indexed is skipped. Each row
  carries its subject, sender and an excerpt (about 180 characters around the body's
  first match, else around the first match in an attachment's text, after the file's
  name) as parts that alternate plain and matched, so the page marks matches
  without handling HTML. On 200,000 messages where nearly every word is in nearly every
  message (a worst case), a search answers in 7 to 15 ms, 40 ms for a single letter.

### Attachment text

The text inside attachments is searched too (`extract.rs`). Which kinds is a setting
(`RSMAIL_ATTACHMENT_TEXT`): `pdf`; `text` (plain text, CSV, HTML, calendar invitations,
attached emails); `office` (.docx, .xlsx, .pptx); `opendocument` (.odt, .ods, .odp); or
`none`. The default is `pdf,text`. An attachment's kind comes from its MIME type, or from
its file name's extension when the type only says "a file" (`application/octet-stream`).

- **When.** After each sync, the account's worker queues `ReadAttachments`. A run reads
  at most 10 attachments, or 5 s worth, newest mail first, then queues the next run
  behind whatever the user queued meanwhile (sending, moving), so those never wait long.
  Attachments over 10 MiB are skipped, and so is mail only in Trash or Junk until it
  leaves them.
- **Allowance.** Each account downloads at most 500 MiB of attachments for text in any 24
  hours, a small share of what providers allow (Gmail: 2.5 GB a day over IMAP).
  `attachments.text_read_at` records each download, so the last day's sizes are the
  allowance spent. Once it is spent, the next run waits until a day after the first
  download it counts. A first backfill of a large mailbox thus takes some days.
- **Only the text is kept** (`attachments.text`, at most 1 MiB each; the file is not
  cached), and an attachment is downloaded once: one whose text cannot be read is marked
  read with none. A trigger on `text` queues the message for the index. A message
  the server will not give is marked read too, so it cannot hold up the rest.
- **Reading.** Text-like parts are decoded in the server, as message bodies are (charset
  included; HTML turned to text; for invitations, only the title, place, description,
  organizer and guests). PDF (`pdf-extract`), Office and OpenDocument files (zip archives
  of XML, read with `zip` and `quick-xml`) need real parsers, which a malformed or
  hostile file could crash, hang or make allocate without end. The worker runs them in a
  child process, rsmail itself as `rsmail extract-text <format>`, with the file on its
  standard input and the text on its standard output. The child has an empty
  environment (no secret key), at most 1 GiB of address space, and 10 s: then it is
  killed. Inside archives, each XML file is read up to 64 MiB, which stops a small entry
  that inflates to gigabytes.

## Security

- **Forward auth.** Every request must carry `Remote-User`. Requests from outside
  `RSMAIL_TRUSTED_PROXIES` (addresses, CIDRs or `gateway`) get 403, because anyone who
  can reach the port directly could forge the header. The container publishes its port on
  the host's loopback only, for nginx on the host.
- **CSRF.** Any request other than GET must have an `Origin` header equal to
  `RSMAIL_PUBLIC_URL`.
- **Secrets.** Mail passwords and ntfy tokens are encrypted with XChaCha20-Poly1305 using
  `RSMAIL_SECRET_KEY` from `.env`. Each value gets a random nonce, and the row id is
  used as associated data, so a ciphertext copied to another row won't decrypt. In
  memory they are held in `secrecy` types and never logged.
- **Showing mail.** Message HTML is cleaned by `ammonia` when stored and served from its
  own endpoint (`/api/messages/{id}/body`) into an `<iframe sandbox>` (no scripts, and no
  same-origin except on a phone, see *One page on a phone*). The response's Content-Security-Policy repeats the sandbox, allows no
  scripts or requests, and blocks remote images by default (`img-src data:`). The "Show
  images" choice reloads the frame with `img-src https: http: data:`; so does the
  "Always load" setting, and a sender on the user's trusted list (an address, or a domain
  and its subdomains). Images sent with the message (`cid:` URLs, which the cleaner keeps)
  are embedded in the served page as `data:` URLs once downloaded: a request from the
  sandboxed frame would carry no sign-in cookie, and `img-src data:` is always allowed.
- **Unsubscribing.** The one-click request (RFC 8058) goes to an address taken from a
  message, which anyone can write. So its client (`unsubscribe.rs`) sends HTTPS only,
  through no proxy, follows no redirect (a `3xx` counts as the sender's answer), and
  connects only to public internet addresses: its resolver drops private, loopback,
  link-local, shared, documentation, multicast and reserved addresses, IPv4 inside IPv6
  included, and refuses a host left with none. The request carries no cookies or
  credentials, only `List-Unsubscribe=One-Click`. A list's page (`http`/`https` only) is
  opened by the browser, never fetched by the server.
- **Downloads.** An attachment is sent with its own type but `Content-Disposition:
  attachment` (saved, never shown in the page), `X-Content-Type-Options: nosniff`, and
  `Content-Security-Policy: sandbox` in case it is opened directly. The file name is
  reduced to its last path segment, with an ASCII stand-in and the real name in
  `filename*` (RFC 6266).
- **Preparing a body** (`display.rs`). Each time a body is served it is adjusted for the
  reader, so a changed setting applies to stored mail at once. The stored HTML is the
  cleaner's html5ever serialization, where a `<` outside a quoted value always starts a
  tag, so a small scanner suffices. *Smallest text*: `font-size` and `font` declarations
  in pixels, points or the `small` keywords, in `style` attributes and `<style>` blocks,
  are raised to the minimum; `<font size>` and the page's base size get a CSS floor.
  Sizes under 4 px are left alone, since templates use them to hide a preview snippet.
  Relative sizes (`em`, `%`) are kept. *Quotes*: a `<blockquote>` deeper than the setting
  is wrapped in `<details>` ("Quoted text"), which opens without script.
- **ntfy privacy.** Each user picks what a push shows: the sender and subject, or only
  "N new messages in <account>". An access token is sent only to the server it was saved
  with: saving another server without a new token forgets the old one.
- **Attachment parsers.** PDF, Office and OpenDocument files are read for search in a
  child process with no environment, a memory cap and a time limit (see *Attachment
  text*), so a hostile file can neither stall nor crash the server, nor reach its key
  through the environment.

## Web UI

The page is one HTML file with Pico CSS, our own stylesheet and vanilla JS, all embedded
in the binary. Theme light/dark follows the OS, with a toggle. Fonts come from Google
Fonts and are chosen in the UI milestone.

- **Header.** App name on the left. On the right is the
  account switcher, modelled on SnappyMail. The button shows the active account's label.
  Its menu lists every account (a check on the active one, and an unread count on each,
  which SnappyMail can't show because it doesn't sync in the background), then
  *Add account*, *Account settings* and *Settings*. There is no *Log out* yet:
  Authelia owns the session, so signing out happens on Authelia's portal.
  Switching accounts is instant because everything is local.
- **Body.** Three panes: folders with unread counts, the message list, and the reader. The
  reader can also sit below the list, or be off (it replaces the list, with a Back
  button). On narrow screens only one pane shows at a time, whatever the setting.
- **Back on narrow screens.** Where one pane shows at a time, the browser's Back (its
  button, or a swipe from the edge) closes the top layer: a dialog or menu, the composer
  (kept as a draft, as *Close* does), the message, the folders. Only Back on the list
  leaves rsmail. Each open layer has a history entry (`syncHistory`); the address never
  changes. A new message started from the list closes back to the list.
- **Touch screens.** Where nothing can hover, everything to tap is at least 44 px and
  fields use at least 16 px text (Safari on iPhone zooms in on smaller ones). List rows
  have no icons: a swipe left deletes, a swipe right marks read or unread. The row slides
  over a strip in the action's colour, whose icon grows once letting go will do it (80 px;
  a quick flick counts from 30 px). A deleted row's gap closes at once, before the server
  answers; a refusal puts the row back and shows a toast. Swipes that start within 20 px
  of the left edge are left to the browser's Back. On a phone the sender and recipients are one line each, whole
  after a tap. While writing with the on-screen keyboard up, the page is as tall as what
  the keyboard leaves, without the top and status bars.
- **Wide mail on a phone.** The body is asked for with `?fit=1`: fixed widths above
  280 px in `width` attributes, `style` and `<style>` become flexible
  (`display::fit_width`). Other screens get the sender's layout as is.
- **One page on a phone.** On a phone the message and its header scroll together under
  the toolbar, and the top bar is hidden while reading or writing. The frame is made as
  tall as its page (`fitFrame`). Reading that height needs the frame to keep rsmail's
  origin, so only `?fit=1` pages are sandboxed with `allow-same-origin`, still without
  scripts; every other body keeps an origin of its own.
- **Message list.** Each row shows the sender, time, subject and snippet, a paperclip
  when there are files, and two icons under the time: an envelope that marks the message
  read or unread (closed while unread, open once read: it shows the message's state, as
  on the reader's button), and a
  trash that deletes it as the reader's *Delete* does (Trash, or for good after a
  confirmation). With a mouse the icons show on the row under the pointer, in room the
  row always keeps; touch screens swipe the row instead (see *Touch screens*). An action the server refuses leaves
  the row as it was, with that icon red and a tooltip saying why. With a mouse, a row
  dragged onto a sidebar folder moves there, as *Move to...* does: the dragged row fades,
  a pill with the subject follows the pointer, and the folder under it gets a ring (not
  the folder the message is in). A refused move marks the row's trash icon. A message
  deleted, archived or moved leaves with a small animation once the server has taken the
  change: a copy of its row is tossed into the folder it went to (it lifts, shrinks along
  an arc and drops into the folder's icon, which squashes; Trash opens its lid), while
  the rows below glide up to close the gap. When that folder cannot be seen (a phone, a
  folder scrolled away), for a message deleted for good, and after a drag, the row only
  fades as the gap closes. With *Reduce Motion* on it goes at once. A refresh from the
  server waits for the row to have gone, so the list does not jump.
- **Search.** A search box under the list's title (`/` focuses it) searches as the user
  types: each keystroke cancels the request before it. The title becomes the count (*12
  results*, or *close matches* when typos were allowed), and the list shows *Top hits*
  then *Newest*, with matched words marked and, when searching all folders, a chip
  naming each message's folder. Next to the box, a button switches between *All folders*
  and the open folder. Rows act as in a folder (open, flags, move, delete, drag);
  scrolling loads the next page. Escape clears the search and goes back to the folder,
  a second Escape leaves the box. *Mark all as read* is disabled while searching, and
  the list shows previews.
- **Mark all as read.** A double check in the list's header, next to the pencil, marks
  every message of the open folder read, loaded or not (`POST /api/folders/{id}/read`,
  which answers how many). It is always there, and disabled while the folder has no
  unread mail. The loaded rows and the count change at once; a toast says how many were
  marked, and a refusal puts everything back with a red toast. The same messages in
  other folders (Gmail labels) are marked too.
- **Empty Trash and Junk.** In Trash and Junk, an *Empty* button follows the folder's
  name in the list's header (disabled while the folder is empty; the buttons after it
  stay put from folder to folder). After a confirmation that gives the count, every
  message of the folder is deleted for good (`POST /api/folders/{id}/empty`, which
  answers how many; any other folder is refused). The folder empties at once locally;
  `Empty` jobs of at most 500 messages then flag their UIDs `\Deleted` and `UID EXPUNGE`
  those only, as *Delete* does, never `1:*`, so mail that reaches the folder meanwhile
  stays. The message rows go once the server has deleted them; a refusal puts the
  messages back and checks the folder again.
- **Folders.** *New folder*, a line under the last folder, opens the form for a new one: its
  name, and the folder it goes in (the top level, an ordinary folder or Archive). An ordinary
  folder's menu offers *New subfolder*, *Rename or move* and *Delete folder*. Its button,
  three dots, takes the unread count's place while the pointer is over the row; on a touch
  screen it always shows, and the menu is a sheet from the bottom. *Delete folder* is
  disabled while the folder has others inside it, with the reason in its tooltip, or under
  it on a phone. Its confirmation says what becomes of the messages, and which rules will pause.
  (`POST /api/accounts/{id}/folders`, `PUT` and `DELETE /api/folders/{id}`.) The form for a
  name stays open, its button busy, until the live `folder_result` arrives, so a refusal
  shows next to the name that caused it. If the live connection drops first, the form says
  so instead of waiting for an answer that may be lost. The open message's *Move to...* and the
  rule form's list follow the folders as they change.
- **Folder colors.** An ordinary folder's menu has a row of dots, seven colors and none, and
  a pick applies at once (`PUT /api/folders/{id}/color`). The color tints the folder's icon,
  also while the folder is open, and its name on a search result. The server stores the
  color's name; app.css has a shade of it for each theme. It is kept in rsmail only, as IMAP
  has no colors, and stays with a folder renamed here. One renamed in another app is a new
  folder to rsmail, so it starts without a color. A folder that becomes a special one, by its
  new name say, shows none, as it has no menu to change it with. Picks made before the server
  has answered are sent one after the other, so the last one stays.
- **List density.** The list is compact by default: the sender and date on one line, the
  subject and the row's icons on the next, with little padding, so nearly twice as many
  rows fit as with previews. *Show previews*, a toggle in the list's header between the
  double check and the pencil (`aria-pressed`, tinted only while on), adds a line with
  the start of each message. It is a setting saved on the server, so it follows the user
  to every browser, but it has its own call (`PUT /api/settings/list-density`) rather
  than going through the settings form: a click in the header should not send back the
  whole form as that browser last loaded it. Switching keeps the first row in sight
  where it was.
- **Reader.** A one-row toolbar above the message, its labels shown when the reader is
  wide enough: *Reply*, *Reply all*, *Forward*, *Archive* (to the Archive folder, or Gmail's All Mail), *Delete* (to
  Trash; *Delete forever*, with a confirmation, in Trash or without one), *Move to...*, a
  funnel (*Make a rule from this message*, below; not on the user's own mail), then on the
  right *Unsubscribe* (a list's message), the remote images button,
  *Mark read*/*Mark unread* and *Star* (`PUT /api/messages/{id}/flags`,
  `POST /api/messages/{id}/move`, `POST /api/messages/{id}/delete`). Keys: `r` reply,
  `a` reply all, `f` forward, `e` archive, `#` or Delete delete, `s` star, `u`
  read/unread, and `c` (with or without a message) a new message. A moved message leaves the list at
  once, and comes back if the server refuses; an error shows on the toolbar, cut to one
  line. An open unread message is marked read after the configured delay. A plain-text
  body collapses quoted lines (`>`) deeper than the setting, like HTML quotes.
- **Fitting the toolbar.** The row never wraps or scrolls. When it would overflow (a
  `ResizeObserver` watches its width), app.js first drops *Unsubscribe*'s label (only
  where a pointer can hover it for the tooltip; on a touch screen it folds instead), then
  folds actions into a *More* menu one at a time: the funnel, *Move to...*, *Star*, *Mark read*,
  *Unsubscribe*, the images button. More lists what is folded, *Move to...* as the same
  select; it is a dropdown under its button, or a sheet from the bottom on a phone. This
  replaced a fixed toolbar that ran off a phone's screen.
- **Remote images.** The reader says whether the HTML has images from the web
  (`remote_images`: an `<img src>`, `background` or CSS `url()` with an `http`, `https`
  or `//` URL). Only then, and only while they are not always allowed, a toolbar button
  shows them: a crossed-out picture, tinted, while they are hidden, whose menu offers
  *Show images this time* and *Always show images from this sender*
  (`POST /api/settings/trusted-senders`); a plain picture once shown. Folded into More,
  it leaves More the tint and a dot. Mail without remote images gets no button and no
  notice.
- **Unsubscribe.** For a message with a List-Unsubscribe header (RFC 2369), kept at
  sync with List-Unsubscribe-Post (`messages.list_unsubscribe`, `one_click`). The reader
  gets the best way the message offers (`unsubscribe`): a one-click request (RFC 8058,
  an `https` address and the Post header), a mail (`mailto:`), or the sender's page. A
  dialog says what will happen ("rsmail will ask trailnotes.example to stop sending mail
  to alex@example.com"). The first two run in the background
  (`POST /api/messages/{id}/unsubscribe`, `202 Accepted`, job `Unsubscribe`); the mail
  goes out through the account's SMTP server and is not filed in Sent. The outcome comes
  back as `unsubscribe_result`, shown in a toast, and a success is recorded per account
  and sender (`unsubscribes`), so the button reads *Unsubscribed* on every message from
  that sender, with the date in its tooltip, and asking again stays possible. A page is
  opened in a new tab (`noopener`, `noreferrer`). A message stored before these fields
  were kept reads them from its kept header block, or opening it queues `FetchHeaders`
  (`unsubscribe_pending`), and `headers_ready` updates the toolbar alone.
- **Rules** (see *Mail rules* above). The funnel opens a form filled in from the open
  message: *From contains* its sender's address. Choosing another part of the message
  swaps in that part's text, unless the user wrote one. If the message was filed
  somewhere already, that folder is chosen; *New folder...*, the last of the choices,
  creates one without leaving the form. *Also move the 3 matching messages in the
  inbox* (ticked for a new rule) applies the rule to what is there; the number comes from
  `POST /api/accounts/{id}/rules/matches` as the form changes. The account menu's *Rules*
  lists an account's rules in their order, with arrows, a switch, *Edit* and *Delete*. On
  a phone the form is a sheet from the bottom, and the list fills the screen with only
  the switch on each rule: tapping one opens the form, which holds the rest.
  - `GET`/`POST /api/accounts/{id}/rules`, `PUT`/`DELETE /api/rules/{id}`,
    `PUT /api/rules/{id}/enabled`, and `POST /api/rules/{id}/shift` (`up` or `down`).
    Creating or changing one answers the rule and the messages it moved (`moved`).
  - `GET /api/messages/{id}` lists the folders that hold the message (`folders`): a
    notification can open one that a rule filed in a folder that is not on screen.
- **All headers.** A `<>` button under the date in the reader's header (not in the
  toolbar, which runs out of room on a phone) opens a dialog with the message's whole
  header block as the server sent it, with *Copy*. Sync reads the header block but keeps
  only what the list and reader need, so `POST /api/messages/{id}/headers` answers
  `{"headers": "..."}` when it was downloaded before, and otherwise queues
  `FetchHeaders` (`202 Accepted`): the worker fetches `BODY.PEEK[HEADER]`, keeps it in
  `messages.headers`, and `headers_ready` tells the dialog to ask again (or why it
  could not be had). Kept only for messages someone looked at, since header blocks
  are often several KB each.
- **Settings** (account menu; `GET`/`PUT /api/settings`). One page for all accounts, saved
  on the server so it follows the user to every browser:
  - General: time format (browser, 12-hour, 24-hour), reading pane (right, below, off),
    smallest text in messages.
  - Reading: mark read after N seconds or never (default 1 s), HTML or plain text when a
    message has both, quote levels shown before the rest collapses, remote images (ask
    or always), and the trusted senders.
  SnappyMail settings rsmail does not need: a check-mail interval (mail arrives through
  IDLE), messages per page (the list scrolls), threads (not in v1), language (English
  only) and the editor (Markdown only). The name on outgoing mail and the signature
  belong to each account (account settings).
  - Writing: a button that makes the browser open `mailto:` links in rsmail
    (`navigator.registerProtocolHandler`, `/?mailto=%s`; the page starts a new message
    from the link and takes it off the address bar).
- **Sync state.** Shown on the folder pane's refresh button: it spins while checking,
  turns red with a dot after a failure, and its tooltip gives the last check time or the
  error. The status bar along the bottom says it in words: "Checking Personal for new
  mail...", "Personal checked at 6:14 PM", or the failure in red. That covers checks from
  the refresh button and those that come on their own. A check that ends at once still
  shows "Checking" for 0.8 s. The bar is always there, one line high, with rsmail's
  version (Cargo.toml's, put in the page by the server) on the right, a link to that
  version's release notes, followed by the GitHub mark, a link to the source (Cargo.toml's
  `repository`). Its text changes, nothing moves. Status changes never move the page's
  content.
- **Quota.** When the mail server reports a storage limit, the bottom of the folder pane
  shows how much of it the active account uses: "6.3 GB of 15 GB" and the percentage
  over a thin bar (1024-based units, like attachment sizes). The bar is grey; from 80% it
  and the percentage turn orange, and from 95% red, with "Almost full" (or "Full") in
  place of the percentage. It is pinned to the pane's bottom, so the folders never move
  for it and a long folder list scrolls under it; without a quota nothing shows.
- **Search work.** While the server catches up on the search index (a backlog that lasts
  over a second, as after a start that rebuilds it) or reads attachments over more than
  one batch, a small orange braille spinner turns in the status bar's left corner; its
  tooltip says what it is ("Indexing 12,345 messages for search"). While it turns it
  pushes the text right by its width and a space; idle, it takes no room. With reduced
  motion it stands still. New mail's few messages and
  attachments are done before they would show.
- **Resizable panes.** On wide screens a splitter sits on each pane border: folders |
  list, and list | reader (which also holds the composer). With the reader below the list,
  the second one sets the list's height. Drag it, or focus it with Tab and use the arrow
  keys (16 px, 64 px with Shift); double-click resets the pane to its default. Sizes are
  kept per browser in localStorage (`rsmail-pane-sizes`), not in the server's settings,
  since a laptop and a large monitor want different ones. They are kept within limits
  (folders 160-480 px, list at least 260 px wide or 120 px high, reader at least 320 px
  wide or 160 px high), and shrink when the window does without losing the saved size.
  Narrow screens show one pane at a time and have no splitters.
- **Compose.** The composer takes the reader's place (the pencil in the list's header, or
  a reply or forward). Its toolbar: *Send* (also Ctrl+Enter), *Attach*, *Discard*, a
  saved-state icon (a check; a spinner while saving; red, with the reason in its tooltip,
  if saving failed, and a click tries again) and *Close*. Below: From, To (with *Cc* and
  *Bcc* toggles), Subject, *Write* and *Preview* tabs, the Markdown textarea with
  `spellcheck="true"`, and the attached files as pills.
  - Tab goes from To to Subject to the text, by way of Cc and Bcc once they are shown, and
    skips the buttons in between. Shift+Tab stops at those too, so the keyboard reaches
    everything. The caret starts above the signature, and after what was written so far in a
    draft opened again without recipients.
  - Drafts live on the server (`POST /api/drafts`, `GET`/`PUT`/`DELETE
    /api/drafts/{id}`). Typing saves 1.5 s after it pauses. The account's worker copies
    a draft to its Drafts folder at most once a minute and when the composer closes
    (`POST /api/drafts/{id}/close`, which carries the last edits, so a closing tab sends
    one `keepalive` request). Each copy has a new Message-ID and replaces the previous
    one. A draft opened and closed untouched is thrown away. Opening a message of the
    Drafts folder opens it in the composer (`POST /api/messages/{id}/edit`): the draft it
    was saved from, or a new one made from it. Opening another message closes the
    composer, keeping the draft.
  - Replies put the caret above the quote: the text, the signature, then
    "On <date>, <sender> wrote:" and the original's text as a blockquote. They go to
    Reply-To, or From (a reply to one's own message goes to its recipients again); reply
    all adds the To and Cc, minus the account's own address. They carry In-Reply-To and
    References, and once sent the original gets `\Answered`. Forwards start with the
    original's header lines and carry its files (downloaded at send time if they are
    not cached).
  - The preview is the HTML recipients get, made by Rust (`POST /api/markdown`). A sent
    message is `multipart/alternative`: the Markdown as the plain-text part (Markdown
    reads well as text), and HTML from `pulldown-cmark`, cleaned by `ammonia`. Single
    line breaks are kept, so signatures and quotes keep their shape.
  - Files are uploaded one at a time as raw bodies (`POST /api/drafts/{id}/files`, the
    name in `X-Filename`, up to 25 MB), so no multipart parsing is needed; they can also
    be dropped onto the composer. `DELETE /api/drafts/{id}/files/{file}` removes one.
  - Address suggestions come from `GET /api/contacts`: the people in the user's mail,
    those written to first, then those heard from most. They match the start of an
    address, a name or a word of it; arrows choose, Enter or Tab picks.
  - Undo send: *Send* queues a `Send` job to run 11 s later and closes the composer. A
    toast counts down 10 s with *Undo* (`POST /api/drafts/{id}/undo`), which takes the
    job back and reopens the draft. The worker sends with SMTP, puts a copy in Sent
    (except on Gmail, which files it itself), deletes the draft's Drafts copy and
    reports `send_result`: "Message sent", or "Not sent: <reason>" with *Open draft*
    (the draft is editable again, the reason on its toolbar). A send interrupted by a
    restart is not retried (it may have gone out): the draft comes back with a warning.
- **Live updates.** `GET /api/live` is a WebSocket carrying JSON events: `account_status`,
  `sync_started`, `sync_finished` (with an error, if any), `mailbox_changed` (a folder's
  messages or counts changed; the page reloads them, and the account menu's unread
  counts, after a short pause), `new_mail` (account, inbox, and each new message's id,
  sender and subject) and `ntfy_result` (the outcome of a test push). Later:
  `parts_ready` (parts of a message were downloaded, or the reason they could not be),
  `headers_ready` (a message's whole header block was downloaded, or why not),
  `message_changed` (a message was read again; the reader reloads it) and `send_result`
  (a draft was sent, or the reason it was not), `folder_result` (a folder was created,
  renamed or deleted, or the reason it was not), `indexing` (how many of the user's
  messages wait for the search index, every 2 s while a backlog lasts, then 0) and
  `reading_attachments` (an account's attachments left to read, before each batch, then
  0) and `quota_changed` (an account's quota after a sync, when it changed; `null` when
  the server stopped reporting one). Later: `job_failed`. A ping every 30 s keeps idle proxies from closing it.
- **Notifications** (account menu, next to Rules). They belong to an account, like its
  rules; the dialog shows those of the open account, and holds both kinds:
  - Browser: permission is asked for on a click, and is the browser's, for all accounts.
    Whether it shows an account's mail is remembered in that browser (localStorage, one
    key per account, by its address, since ids are used again; 0.1.26 went by id, and the
    page takes that over; the single key of versions up to 0.1.25 still counts for an
    account without its own). A tab shows `new_mail` only while rsmail is not in front. The
    notification is tagged per account, so several open tabs replace rather than stack
    theirs. Clicking it focuses the tab and opens the message.
  - ntfy (`GET`/`PUT /api/accounts/{id}/notifications`, and `POST .../test`): on or off,
    server URL, topic, optional access token (encrypted, never sent back) and the detail
    level. Switched off, the rest is kept, and a server or topic that could not be used
    is not refused but left as it was: the fields are greyed out then. A new account
    starts with a copy of the user's newest account's settings, so the server and token
    are typed once, and someone who keeps subjects from the ntfy server need not think of
    it again. The token is encrypted for its owner rather than for the account, which
    makes that copy possible. Up to 0.1.25 these settings were the user's: the migration
    gave every account a copy. A push names the sender and subject of one message, lists
    up to five of several, or with "count" says only how many arrived. What tapping it
    opens is a setting (`ntfy_open`, ntfy's `click`): rsmail (`RSMAIL_PUBLIC_URL`, the
    default), Apple Mail (`message://`), or the Gmail app (`googlegmail://`). A push
    about one message whose Message-ID is known opens it in Apple Mail
    (`message://%3C<Message-ID>%3E`, percent-encoded but for letters, digits and
    `-._~@`), which finds it when the account is set up there too; a push about several
    opens the app. A switch (`ntfy_clear`, on by default) removes a push once its mail is
    read (see *Notifier*). The mail apps open only where installed (Apple Mail on iPhone,
    iPad and Mac); both were checked on an iPhone.
- **Attachments.** Clicking one (`POST /api/messages/{id}/attachments/{section}`) answers
  `{"ready": true}` when it is in the cache; otherwise it queues a `FetchParts` job
  (`202 Accepted`) and its paperclip turns into a spinner until `parts_ready` arrives.
  The page then follows a link to `GET` the same URL, which saves the file. Opening a
  message queues `FetchParts` for its inline images that aren't downloaded
  (`images_pending`); when they arrive, the message frame reloads with them.

It is a WebSocket rather than Server-Sent Events because rouille's HTTP layer buffers
streamed bodies in 8 KB chunks, which would delay events. WebSocket frames are flushed
as soon as they are sent. On nginx the proxy needs the usual `Upgrade` headers (Caddy and
Traefik need no change). Each open tab holds one thread, which is fine at this scale.

## Configuration

Every setting is a command-line flag that falls back to an environment variable (from the
container, or `.env` for local runs) and then to its default: flag, then variable, then
default (clap with `derive` and `env`). A variable set to an empty value counts as unset,
so an unset `${NAME}` in a compose file falls back to the default. `rsmail --help` lists
everything, with the values the variables currently give.

| Flag | Variable | Purpose |
|---|---|---|
| (none) | `RSMAIL_SECRET_KEY` | 32-byte key, base64. Encrypts mail passwords and ntfy tokens. Deliberately not a flag: arguments show in `ps` and `docker inspect`. |
| `-k, --key-file` | `RSMAIL_SECRET_KEY_FILE` | File holding the key in base64 (a Docker secret). Wins over `RSMAIL_SECRET_KEY`. |
| `--db` | `RSMAIL_DB_PATH` | SQLite file, default `/data/rsmail.db`. Downloaded attachments go in `attachments/` next to it, and the search index in `search/`. |
| `--cache-mb` | `RSMAIL_CACHE_MB` | Most disk space for downloaded attachments, in MiB, default `1024`. The least recently used go first. |
| `--attachment-text` | `RSMAIL_ATTACHMENT_TEXT` | Attachments whose text is downloaded in the background and searched, comma-separated: `pdf`, `text`, `office`, `opendocument`, or `none`. Default `pdf,text`. |
| `-a, --address` | `RSMAIL_ADDRESS` | Listen address, default `0.0.0.0`. |
| `-p, --port` | `RSMAIL_PORT` | Listen port, default `8080`. |
| `--trusted-proxies` | `RSMAIL_TRUSTED_PROXIES` | Required. Comma-separated addresses or CIDRs allowed to connect and send `Remote-User`, such as the proxy network. `gateway` stands for the default gateway from `/proc/net/route`, read at startup: in a container on a Docker network, the host. |
| `--public-url` | `RSMAIL_PUBLIC_URL` | Required. External URL. Used for the Origin check and in ntfy click links. |
| `--dev-user` | `RSMAIL_DEV_USER` | Debug builds only (hidden and ignored in release builds): user assumed when `Remote-User` is absent, for local trials. |

So a container needs only the key (or key file), the trusted proxies and the public URL;
the database path and the listening address have container defaults.

Without a proxy in front (local trials), the browser's address must equal
`RSMAIL_PUBLIC_URL` and its computer must be in `RSMAIL_TRUSTED_PROXIES`. The page shows a
warning when it is opened at another address, the server logs refused Origins, and at
startup it logs the address to open (and warns when a local public URL's port differs
from the listening port). rsmail binds its port before it resumes jobs and starts
watchers, so a second copy that cannot listen touches nothing.

Per-user settings (display and reading preferences, trusted senders) and per-account ones
(rules, notifications) are stored in the database and edited in the app.

## Crates

`rouille` (HTTP and WebSockets) with `tiny_http` and `socket2` for its listening socket,
`rusqlite` with `bundled` (SQLite), `tantivy` with only
`mmap` (the search index; it stores no documents, so no compression features),
`pdf-extract`, `zip` (reading deflated entries only) and `quick-xml` (the text inside
attachments), `rlimit` (the memory cap of the process that reads them),
`r2d2_sqlite` (connection pool), `imap` without its TLS features, `rustls` with
`aws-lc-rs` and `webpki-roots` (one TLS stack for IMAP and SMTP, with post-quantum key
exchange), `mail-parser` (MIME), `lettre` with the sync SMTP transport, `ammonia` (HTML
cleaning), `pulldown-cmark` (Markdown), `chacha20poly1305` (secrets), `secrecy`, `ureq`
(ntfy), `ipnet` (proxy CIDRs), `clap` with `derive` and `env` (flags with variable
fallbacks), `serde`/`serde_json`, `thiserror`/`anyhow`, `tracing`,
`dotenvy`. The event bus uses std `mpsc` channels.

`imap` is still a prerelease (`3.0.0-alpha.15`), and a prerelease must be pinned exactly,
which is an exception to the no-patch-version rule. All IMAP use goes through our own
`MailStore` trait (opened by a `MailConnector`). That keeps a later swap small and lets
tests use an in-memory fake server; the IMAP implementation itself is tested against a
scripted session.

## Deployment

Step by step in [deploy/README.md](deploy/README.md). The code and the images are public,
so neither holds configuration or secrets: those come from the server when the container
starts.

- **Image.** A multi-stage Dockerfile builds the release binary (`rust:1-slim-trixie`,
  dependencies in their own cached layer) into `debian:trixie-slim`: the same Debian
  release, so the same glibc, with a shell for troubleshooting (`docker compose exec
  rsmail bash`). An unprivileged user (65532) unless compose says otherwise. GitHub Actions checks every push
  and pull request (fmt, clippy, tests), and a clippy warning fails it: `Cargo.toml` lists
  the lints, `clippy.toml` exempts tests from those against panicking. The version in `Cargo.toml` decides releases:
  a push to `main` whose version has no `v<version>` tag yet publishes
  `ghcr.io/uintptr/rsmail:<version>`, `:<major>.<minor>` and `:latest`, then creates the
  tag and a GitHub release. Its notes are the messages of the commits since the release
  before (`.github/release_notes.py`), so a commit's message is written for them too.
  Other pushes publish nothing. Images are for linux/arm64 only for now, the
  server's architecture; linux/amd64 is commented out of the workflow's matrix, ready to
  come back. Each architecture builds natively on its own runner (GitHub's arm64 runners
  are free for public repositories; Rust under emulation would take many times longer),
  pushed by digest, and a last job puts them all under the tags.
- **Compose** (`deploy/compose.yaml`). Everything lives in the compose file's folder:
  `data/` mounted at `/data` (the database, the attachment cache and the search index), the key in
  `secret_key` (mounted as a Docker secret, read through `RSMAIL_SECRET_KEY_FILE`), and
  `.env`. rsmail runs as the folder's owner (`RSMAIL_USER`, uid:gid), so its files can be
  read and copied without sudo. `init: true` makes `docker stop` immediate. The container is on the same host as nginx and Authelia. Its port is
  published on `127.0.0.1` only. nginx's connections arrive from the gateway of the
  network Docker gives rsmail, the only address trusted: `RSMAIL_TRUSTED_PROXIES=gateway`
  has rsmail look it up at startup, so the compose file fixes no subnet that could collide
  with another network's.
  Other containers are refused, even on rsmail's own network. With nginx in a container,
  rsmail joins its network instead, and trusts nginx's fixed address there.
- **nginx** (`deploy/nginx.conf`). Authelia's `auth_request` on every route, with
  `Remote-User` always set by nginx, the WebSocket upgrade headers, and
  `client_max_body_size 26m` for 25 MB attachments.

## Milestones

1. **Foundation (done).** Config, schema and migrations, forward auth with proxy and Origin
   checks, secret encryption, account create/edit/delete with a connection test, and the
   UI shell with the account switcher.
2. **Read (done).** Sync of folders, headers and text bodies; the message
   list; the reader with cleaned HTML and the image toggle; a refresh button. Accounts
   sync at startup, after they are saved, and on refresh.
3. **Live (built, in testing).** Watcher threads (IDLE, or polling), STATUS skipping and
   CONDSTORE, kept worker sessions, inbox unread counts in the account menu, browser
   notifications, and ntfy pushes, set per account, with a test button.
4. **Actions.** Settings for all accounts, read/unread, star, archive, move and delete
   (built, in testing); attachment download and inline images (built, in testing).
5. **Write (built, in testing).** Compose with Markdown preview, reply/forward, attachment
   upload, SMTP send with undo, Sent handling, drafts, address suggestions, a signature
   per account. Registering rsmail as the browser's `mailto:` handler
   (`navigator.registerProtocolHandler`), a button on the Settings page.
6. **Ship.** The image, its CI and the compose file with nginx notes (built, in testing).
   Possibly a *Log out* menu item that links to Authelia's logout page (an optional
   `--logout-url`).
7. **Search (built, in testing).** The tantivy index, its indexer thread, the search box,
   and the text inside attachments, read in the background within a daily allowance.
8. **Mail rules (built, in testing).** Filing new mail in folders as it arrives.
9. **Folders (built, in testing).** Creating, renaming, moving and deleting them. Not tried
   on a Gmail account yet.

## Risks

- **`imap` crate maturity.** It is an alpha release and lacks QRESYNC. The trait boundary
  limits the damage, and raw commands can fill gaps.
- **First sync.** A large mailbox takes a while to sync for the first time. Syncing newest
  first makes it usable early, and fetching only text keeps it well under Gmail's daily
  IMAP download cap.
- **Provider quirks.** IDLE and CONDSTORE support vary, so every extension is optional and
  has a fallback. Hushmail has both (verified: two hours of IDLE without a drop, new mail
  stored about a second after the server announced it). When mail changed a moment ago it
  answers IDLE with that change before the go-ahead (`+ idling`), which the `imap` crate
  cannot handle; `idle.rs` puts the go-ahead first. Other clients there mark a
  message `\Deleted` before expunging it; rsmail keeps showing such a message until the
  expunge (milestone 4 may hide it).
