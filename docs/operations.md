# Background operation on macOS

## Start at login

For a new local installation, install the release binary at a stable path
and create the private token using the [setup instructions](../README.md).
Check that port 4320 is free and that no other worker uses the same watch store.
For a working authenticated bridge, keep it and install only the watch job.

From the repository root, run the following as your normal macOS user. Set
`binary` to the installed path. This example uses the default token, database
and port. The jobs restart on failure and run only while you are logged in.

```sh
binary="$HOME/.cargo/bin/whatsapp-mcp"
agents="$HOME/Library/LaunchAgents"
mkdir -p "$agents"
for mode in serve watch-service
do
  label="io.github.santissimoo.whatsapp-mcp.$mode"
  plist="$agents/$label.plist"
  if [ -e "$plist" ]; then
    echo "Already configured: $label"
    continue
  fi
  plutil -create xml1 "$plist" &&
  plutil -insert Label -string "$label" "$plist" &&
  plutil -insert ProgramArguments -json '[]' "$plist" &&
  plutil -insert ProgramArguments.0 -string "$binary" "$plist" &&
  plutil -insert ProgramArguments.1 -string "--$mode" "$plist" &&
  plutil -insert KeepAlive -bool YES "$plist" &&
  plutil -lint "$plist" &&
  launchctl bootstrap "gui/$(id -u)" "$plist"
done
```

After a restart check `queries.whatsapp_status` and the watch's `lastOkAt`.
If you use a custom database or a signed companion, set the same
`EnvironmentVariables` in both plists. For a nondefault HTTP port set
`WHATSAPP_MCP_PORT` on the serve job and change the URL in the Executor app.
Keep credentials out of the plists. `WHATSAPP_MCP_TOKEN_FILE` takes a file path.

To stop a job, set `mode=serve` or `mode=watch-service` and run

```sh
label="io.github.santissimoo.whatsapp-mcp.$mode"
launchctl bootout "gui/$(id -u)/$label"
```

Move that job's plist out of `~/Library/LaunchAgents` to prevent login startup.
Stopping the HTTP endpoint leaves the watch worker running. Before removing
the installation, delete unneeded watches and their T3 webhook tasks. Protect
the service directory and backups even after shutdown.

## Existing Executor apps

Some installations define the provider in a separate `provider.ts` under the
name `WhatsApp v2`. The fresh-install app in this repo defines `WhatsApp Desktop`
with a health check. Preserve the installed provider definition, account binding
and app ID when updating a bridge. Replacing the provider can disconnect the
saved account. The endpoint, bearer header, and eleven tool paths are shared.

For a legacy installation, stage a copy of `executor-app` outside Git. Keep
the installed app's trusted `provider.ts` in that copy, exporting the existing
`provider`. Keep `connection.ts` and `index.ts` from this version. The latter
uses `accountRouter` and `mcpRouter` with explicit query and mutation kinds.
Do not copy an old `accountOperations` entry point or its SDK-only manifest.
Check the exact framework release on the target host and typecheck the staged
app with that release before deployment. Leave an unavailable installation
in place until its authenticated local bridge and signed reader are ready.

Older instructions assume every webhook includes `messagesText`. New watches
default to metadata only. Keep the text permission explicit, and check
`includeMessageText` and `expiresAt` before relying on a webhook template.
Changing the binary alone does not update Executor's displayed instructions.

## Verify background Executor installations

A terminal `--status` success does **not** prove that a launch agent can read the
protected container. Test through the deployed HTTP endpoint after installation,
updates, and a background-service restart:

```sh
python3 scripts/check-executor.py --key-file "$HOME/Library/Application Support/whatsapp-mcp/token"
```

The default endpoint is `http://127.0.0.1:4320/whatsapp/mcp`. The check uses the
local bearer key, verifies database access and schema, and exercises
chat/message reads. It prints no keys, contact names, or message contents, and
never sends a message. Use `--legacy-paths` for an older bridge that uses bare
tool names. A missing grant fails the check even when the status tool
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

## Independent macOS launch from a background bridge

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

## Optional branding for legacy bridges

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
