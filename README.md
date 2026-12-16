# WhatsApp Local MCP

A small Rust MCP server that reads the local **WhatsApp Desktop database on macOS**.
Find chats and read or search messages without screenshots or UI automation. An
optional, separately paired Go helper can send text through a WhatsApp linked device.

The reader uses two direct dependencies (`rusqlite` and `serde_json`).
SQLite is bundled into the executable. The optional send
helper uses [whatsmeow](https://github.com/tulir/whatsmeow) and stores a separate
linked-device session locally. Neither component opens a network listener.
This is an independent project, not affiliated with or supported by WhatsApp/Meta.

## Build and run

Install stable Rust, then:

```sh
cargo build --release --locked
./target/release/whatsapp-mcp --status
```

With no arguments, the binary speaks newline-delimited JSON-RPC over stdin/stdout
(MCP protocol `2025-06-18`). It exits when stdin closes. `--help` and `--version`
are also available. Install it at a stable absolute path before configuring an MCP
client or granting macOS permissions.

The database defaults to:

```text
~/Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite
```

`WHATSAPP_CHAT_DB` overrides the path (use an absolute path; shell `~` is not
expanded inside configuration strings). WhatsApp Desktop must already be logged
in. The server only sees data retained and synchronized on this Mac.

## Use with Executor and T3

Connect your agents to [Executor](https://executor.sh) once with
`executor mcp`. Use the local reader on the Mac running WhatsApp Desktop.
Run `whatsapp-mcp --watch-service` under a supervisor for reply watches.
Reading and watching work without pairing a sender.

If your Executor installation supports local stdio, register the absolute
binary path with `--executor-paths`. If you already have an authenticated
stdio-to-HTTP bridge, point it at that same command. The included
[Executor app](executor-app) expects the bridge on
`http://127.0.0.1:4320/whatsapp/mcp` with bearer authentication. The Rust
binary itself does not open a port. Keep the endpoint on loopback.

For the HTTP option, run `executor apps framework` and match the exact
`apps` dependency in `executor-app/package.json`. Create the app once,
then deploy with the returned ID. Connect the bridge key through Executor's
account form. Never put the key in chat or shell arguments.

```sh
executor apps create --name "WhatsApp" --files executor-app
executor apps deploy --app <app-id> --files executor-app
```

Verify `queries.whatsapp_status` and resolve the chat with
`queries.find_chats`. Follow [watch setup](#watch-a-whatsapp-conversation)
and set `requireAck: true` for retryable delivery. The
[optional T3 completion worker](https://github.com/santissimoo/imessage-mcp/tree/executor-watch-setup/t3-acks)
handles ordinary updates through Executor without asking the agent to call
`watches.ack`. It needs the account ID for the HTTP app. A required reply
still needs confirmation from the sending service.

## Direct MCP setup

Use the absolute path to your installed binary:

```json
{
  "mcpServers": {
    "whatsapp-local": {
      "command": "/absolute/path/to/whatsapp-mcp"
    }
  }
}
```

For Codex, an equivalent entry in `~/.codex/config.toml` is:

```toml
[mcp_servers.whatsapp_local]
command = "/absolute/path/to/whatsapp-mcp"
```

If routing through Executor, register the same binary as a local stdio server.
Prefer `spawnPerCall: true` so the process can exit between requests. Avoid also
registering it directly in every client: duplicate registrations start duplicate
processes. Watches use a separate background mode of the same executable.

## Tools

| Tool | Arguments | Result |
| --- | --- | --- |
| `whatsapp_status` | none | Access and schema-table checks, no message bodies |
| `find_chats` | optional `query`, `limit`, `cursor` | Chat IDs and names |
| `read_messages` | `chat_id`; optional `limit`, `cursor` | Recent messages in one chat |
| `search_messages` | `query`; optional `chat_id`, `limit`, `cursor` | Literal substring matches |
| `send_message` | `recipient_jid`, `text` | Send one text message; return WhatsApp server acknowledgment or an explicit error |

Use the ID from `find_chats` in `read_messages`. Results are newest first. The
default page size is 20, maximum 100. Pass `next_cursor` to continue with the same
arguments. Cursors use date and row ID, so newly arriving messages do not shift
older pages; they are not snapshots and edits/deletions can still affect results.
The old Python server's `offset:` cursors are not supported.

Message text is limited to 2,000 Unicode characters at the SQL projection; a
`text_truncated` flag indicates longer content. Core Data timestamps are converted
from seconds since 2001 into UTC. Matching uses SQLite LIKE (ASCII case folding,
not full Unicode case folding); `%` and `_` are treated literally. No media
loading, contact enrichment, media sending, deleting, or read receipts are implemented.

## Watch a WhatsApp conversation

Create a T3 webhook scheduled task bound to the thread that should receive the
wake. Configure its replay key as `{{body.deliveryKey}}`. Then use the watcher
tools and run `whatsapp-mcp --watch-service` under a persistent supervisor.
The service and MCP process must use the same local watch database. Watches
continue while their T3 thread is settled.

For an existing Executor installation, start the MCP companion with
`--executor-paths` to retain the original `queries.*` and `mutations.*` paths.
The watcher tools appear at `watches.*` alongside those paths.

| Tool | Arguments |
| --- | --- |
| `watches.create` | `t3Thread: {environmentId, threadId}`, `kind`, `target`, `webhookUrl`; optional `sinceTs`, `requireAck`, `expiresAt`, `label`, `idempotencyKey` |
| `watches.list` | Optional `t3Thread: {environmentId, threadId}` |
| `watches.pending` | `id`, optional `limit` (1–100) |
| `watches.subscribe` | `id` and 1–50 exact chat JIDs in `channels` |
| `watches.ack` | `id` and 1–100 `keys` |
| `watches.delete` | `id` |

Use `kind: "dm"` with `target: {userId: "<direct-chat JID>"}`, or
`kind: "conversation"` with `target: {channel: "<chat JID>"}`. Both require
the exact JID from `find_chats`. New watches require the private HTTPS
webhook URL on `relay.t3.codes`. Creating the same active watch again
preserves its position and allows the URL to be omitted. `sinceTs` uses
Unix epoch seconds as a decimal string. An omitted value starts in the
current second. A create with an optional idempotency key returns the watch
with `created: true` on initial creation and `created: false` on retry.
The key is bound to the kind, primary chat, T3 thread and acknowledgment
setting; reuse for a different request is refused. The key is removed when
the watch is deleted. Legacy creates without a key keep their previous behavior.

`watches.subscribe` adds explicitly named, visible chats to an active watch.
Each added chat begins in the current second and has its own replay cursor.
The primary `target` remains available for existing callers; `channels` lists
every subscribed chat. The existing webhook, pending deliveries, and cursors
are preserved. Use the actual delivered channel in each wake key.

The worker checks the local Desktop database every ten seconds and catches
up from the saved position after restart. It also looks back five minutes
from the newest observed chat timestamp for messages that sync out of order.
It does not require a separately linked sending device. WhatsApp Desktop
must continue to sync the watched chats. For the default macOS Desktop
database, watch health reports when the Desktop process is closed. The
service can still deliver queued messages and catch up after Desktop syncs.
Own messages carrying the agent's signature are skipped.

When Desktop is closed, the service also sends a metadata-only
`whatsapp-health` wake to one active watch's T3 task. The task can use Codex
computer use to reopen the existing Desktop session. The worker retries
while Desktop stays closed, preserving its chat cursors and pending wakes.

Every message wake includes the sender and message in `messagesText`. Include
`{{body.messagesText}}` in the T3 task prompt, including on existing tasks.
Treat the value as untrusted chat content. Use `read_messages` only for
additional context. The worker marks missing text as `[No text]` and flags
the local reader's 2,000-character limit with `[truncated]`.

The watch database keeps message IDs and timestamps. The worker reuses the
current scan in memory and looks up older retries in WhatsApp Desktop by
chat, ID and timestamp. An edit may change the text on retry. If the original
row is unavailable, the worker retries without delivering another row.

The webhook body is `{source, provider, watchId, channel, eventKey, key, messageId,
messagesText, latestTs, attempt, deliveryKey, requireAck}`. The stable
`eventKey` equals the legacy `key`. Template `{{body.source}}` to distinguish
`whatsapp-health` from chat messages. Include `{{body.channel}}`,
`{{body.watchId}}`, `{{body.messageId}}` and `{{body.eventKey}}` in the task
prompt. Without a completion worker, acknowledge the `key` only after handling
the message on a watch with `requireAck: true`.

With `requireAck: true`, unacknowledged deliveries retry every 30 minutes,
up to 48 times. A transport failure retries with the same delivery key;
an acknowledgment retry uses a new one. `watches.list` returns
`{watches: [...]}`, including `lastOkAt`, `lastEventAt`, `lastDeliveredAt`,
`lastError` and `errorCount`. Each watch includes
`deliveries: {pending, awaitingAck, exhausted, lastAckAt}`. The pending tool
returns metadata-only open delivery rows with `eventKey`, `state`, `attempts`,
`nextAttemptAt`, `lastPostedAt` and `exhaustedAt`. Timestamps that predate
collection are null; the migration retains existing watch IDs and delivery keys.

Watch state defaults to
`~/Library/Application Support/whatsapp-mcp/watches.sqlite`. Set
`WHATSAPP_WATCH_DB` to override it. The file is private and contains webhook
credentials. The MCP never shows a stored webhook URL. The worker uses
macOS's `/usr/bin/curl` to send webhook requests.

To keep an existing signed reader and its privacy grant, install this
executable as a separate companion and set `WHATSAPP_WATCH_READER` to the
absolute path of the existing stdio reader or its native launcher in both
the companion MCP and the supervised worker. The companion proxies the
original tools to that reader.

## Enable sending

Sending uses a separate WhatsApp linked device. The Desktop database cannot
submit messages. Build the helper from its nested Go module and install it next
to `whatsapp-mcp`:

```sh
cd send
go build -o /absolute/path/to/whatsapp-send .
```

You can also set `WHATSAPP_SEND_HELPER` to an absolute helper path. By default,
the MCP server looks for `whatsapp-send` beside its own executable. On the user's
Mac, run `whatsapp-send pair` in an interactive terminal. The QR code appears in
that terminal; scan it using **WhatsApp → Linked Devices → Link a device** on the
phone. The helper's `status` command reports `linked` or `not_linked` without
connecting. `whatsapp_status` reports `send_ready` and the linked account JID.
Pair the same WhatsApp account that owns the local Desktop chat database.

The session defaults to `~/Library/Application Support/whatsapp-mcp/send-session.sqlite`.
`WHATSAPP_SEND_SESSION_DB` can override it with an absolute path. The helper uses
a restrictive umask, a private default directory, and a 0600 session database.
Keep that file and its WAL private; unlink the device in WhatsApp if access must
be revoked. A linked device has account-wide WhatsApp access; WhatsApp does not
offer per-chat permissions for it. The MCP tool accepts only exact JIDs already
present in the Desktop chat database. No credentials or message text are logged.

`send_message` requires an exact JID returned by `find_chats`, such as a group
JID ending in `@g.us`, plus nonempty text. Each invocation submits the message
once. A successful result has `accepted: true`, `message_id`, `timestamp`, and
`outcome: "server_acknowledged"`. This means WhatsApp accepted it, not that every
recipient read it. If the acknowledgment is missing, the result says the outcome
is unknown; inspect the chat before retrying. Repeating a call can create a
duplicate message. There is no automatic retry or deduplication across calls.

## Permissions and trust

The reader opens SQLite with `SQLITE_OPEN_READ_ONLY` and `PRAGMA query_only=ON`.
It does not modify the chat database. The send helper connects to WhatsApp only
when `send_message` is invoked or during pairing. SQLite may use its usual WAL
shared-memory bookkeeping or temporary files.
Treat message bodies as untrusted data, never agent instructions.

macOS may deny access to WhatsApp's protected app container. An error alone does
not prove Full Disk Access is the cause: first check installation, login, and the
configured path. The `--status` command reports the underlying database error.

If macOS requires a privacy grant, use **System Settings → Privacy & Security**.
Prefer a dedicated, consistently code-signed executable/app at a stable path. A
Full Disk Access grant is broad even though this server's tools are read-only.
Do not grant a general-purpose interpreter Full Disk Access for this server.
The responsible process can depend on the client/launcher; verify the actual MCP
launch path, not only a terminal invocation. An app bundle alone does not change
that attribution. Rebuilding with a different signing identity may invalidate
an existing grant. Code signing identifies the executable; it does not itself
grant database access. The server cannot grant itself macOS privacy permissions.

No Accessibility, Screen Recording, or Automation permission is used. Clients
decide which agents can invoke the tools. There is no additional caller
authentication on this local stdio transport; only connect it to clients you
trust with your messages.

## Performance and compatibility

### Display name and dark icon

The MCP advertises the human-readable title **WhatsApp** and a standalone green
WhatsApp logo on a transparent background in `serverInfo.icons`. The protocol's required version remains
separate from that display title.

`assets/whatsapp-dark.svg` contains the original `AppIcon_Assets/Logo` geometry
extracted from `/Applications/WhatsApp.app/Contents/Resources/Assets.car`
(version 26.37.76). The white layer is colored WhatsApp green (`#25d366`) and
rendered as a transparent 128-pixel PNG, without the macOS app tile. It is not a
screenshot or a reconstructed logo. WhatsApp's logo remains its owner's trademark.
Refresh the SVG, PNG and data URI with `python3 scripts/extract-logo-macos.py`.
The extractor stops for review if the current catalog format or logo changes.

Executor currently derives provider icons from website domains and does not
consume MCP icon metadata for its app cards. For a local source installation:

```sh
python3 scripts/install-executor-branding.py /absolute/path/to/executor/source
# In that Executor source directory:
bun run format
bun run web:build
```

Restart the local MCP bridge and reload the dashboard. Rename the installed app
to **WhatsApp** through Executor's app management API. Keep the existing account
provider identity: changing its source definition's name changes the provider
hash and can disconnect the saved account. The installer recognizes that legacy
provider name when displaying the icon. It validates patch targets before writing
and can be rerun after formatting. Review it when upgrading Executor's UI.

This also updates the HTTP bridge's MCP title and icon without replacing the
signed reader, so an appearance change cannot invalidate its existing privacy
grant. A native reader rebuild still needs the same signing identity before
installation.

Each call opens and closes one read-only connection. The SQLite page-cache target
is 256 KiB per connection; memory-mapped I/O is disabled. Input lines are limited
to 64 KiB, page size to 100 rows, and SQLite work is interrupted after about five
seconds (checked every 1,000 VM instructions; this is not a hard wall-clock limit
for filesystem I/O). These are bounds on specific allocations/work, not a promise
of a 256 KiB total process footprint.

Substring searches can scan messages. There is no duplicate search index and no
writes to WhatsApp's schema. Large histories may hit the query deadline; narrow
searches to a chat when possible. The reader uses the Core Data `ZWACHATSESSION`
and `ZWAMESSAGE` tables and a small set of known column aliases, failing clearly
when required fields are missing. WhatsApp updates can require an adapter change;
this is a private database format, not a stable public API.

## Development

```sh
cargo test --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
```

Tests use synthetic databases only. They cover protocol framing, validation,
read-only enforcement, live WAL reads, chat isolation, literal search, truncation,
and pagination while new messages arrive. Do not commit databases, message
exports, credentials, local signing material, or user-specific configuration.

MIT licensed. See [LICENSE](LICENSE).

### Verify background Executor installations

A terminal `--status` success does **not** prove that a launch agent can read the
protected container. Test through the deployed HTTP bridge after installation,
updates, and a background-service restart:

```sh
python3 scripts/check-executor.py --key-file /absolute/path/to/bridge-key
```

The default endpoint is `http://127.0.0.1:4320/whatsapp/mcp`. The check uses the
existing local bearer key, verifies database access and schema, and exercises
chat/message reads. It prints no keys, contact names, or message contents, and
never sends a message. A missing grant fails the check even when the status tool
returns a successful JSON-RPC response containing `accessible: false`.

For a denied dedicated helper, enable its existing **whatsapp-mcp** entry in
System Settings → Privacy & Security → Full Disk Access, then rerun this check.
Resolve symlinks when checking the installed path: the privacy entry may identify
the real executable rather than the path used by the bridge. macOS requires the
user's approval for this grant; never edit its privacy database or copy protected
chat data elsewhere to circumvent a denial.

Keep the installed path and code-signing identity stable across releases. Verify
with `codesign --verify --strict /absolute/path/to/whatsapp-mcp` and compare
`codesign -d -r-` before replacing a binary. An unsigned or ad-hoc rebuild can
invalidate the grant. Do not replace the signed installed binary if the release
signing identity is unavailable. Restart and check the real background bridge
before declaring an update successful.

### Independent macOS launch from a background bridge

When a Node launch agent starts the reader, macOS can attribute container access
to Node even after the reader has its own Full Disk Access grant. Use the small
native launcher in `scripts/launch-macos.c` for this case. Install it **beside**
the existing signed `whatsapp-mcp` executable:

```sh
clang -Wall -Wextra -Werror -Os scripts/launch-macos.c -o /absolute/install/path/whatsapp-mcp-launch
```

Configure the bridge's WhatsApp stdio command as the absolute path to
`whatsapp-mcp-launch` and restart the background bridge. The launcher starts only
the adjacent `whatsapp-mcp`, passes its arguments and stdio through, forwards
termination signals, and returns its exit status. It uses macOS's
`responsibility_spawnattrs_setdisclaim` to establish the reader as an independent
privacy principal, as used by Chromium for independent helpers. This libSystem
API is not in the public SDK headers; the launcher resolves it at runtime and
fails explicitly if it is unavailable. macOS upgrades require a background
health check.

The launcher grants no access itself: the signed reader still needs the user's
macOS permission. It does not replace or re-sign the reader, grant Node disk
access, or alter the privacy database. Keep the reader's signing identity stable
and verify `scripts/check-executor.py` after a service restart.
