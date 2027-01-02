# möbius CLI

`mobius-cli` is the reference Ratatui client for a `mobius-gateway`. The gateway owns Bot
profiles, providers, chats, sandboxing, usage, and routines.

## Install the client

Download one `mobius-cli` archive and checksum from
[GitHub Releases](https://github.com/citizenhicks/mobius/releases):

- Apple Silicon macOS: `aarch64-apple-darwin`
- x86_64 Linux: `x86_64-unknown-linux-gnu`

Verify with `shasum -a 256 -c FILE.sha256`, extract the included `mobius`,
`mobius-gateway`, and `cloudflared` binaries into one directory, and put it on your `PATH`. Rust users and other
macOS or Linux architectures can install both commands with Rust 1.100.0 or newer:

```sh
cargo install --locked mobius-cli
```

## Gateway included

The CLI package installs its gateway beside `mobius`; the core `mobius` crate is linked into the
binaries. Run the CLI from the workspace for the chat you want to create:

```sh
cd /path/to/repository
mobius
```

With no explicit gateway endpoint or token, the first run initializes the machine-wide default
gateway with both a loopback listener and Cloudflare Quick Tunnel, provisions the CLI's local
credential, and starts `mobius-gateway` in the background. A later `mobius-gateway connect`
advertises the local TCP and public WSS endpoints with one pairing code that works through either
endpoint. On an empty gateway, plain `mobius` opens provider setup; the gateway then creates the
default Mobius Bot. A new local workspace opens the Bot picker; choose a Bot and press Enter to
start. `/new` and `/workspace <gateway-path>` open the same picker later. For a source checkout,
build both commands from the CLI package:

```sh
cargo build -p mobius-cli
cargo run -p mobius-cli --bin mobius
```

Plaintext is restricted to loopback. A gateway reachable over the network must use an
ML-DSA-65 certificate matching its hostname. Install the gateway’s ML-DSA-65 trust root independently and set `SSL_CERT_FILE` to the PEM trust bundle on the CLI machine. Initialize it once, then run the
supervised connection flow while the gateway is stopped:

```sh
mobius-gateway init --listen 0.0.0.0:8741 \
  --tls-cert /absolute/path/fullchain.pem \
  --tls-key /absolute/path/private-key.pem
mobius-gateway connect --endpoint tls://gateway.example:8741
```

Then use the endpoint and one-time code it displays on the client machine:

```sh
mobius pair tls://gateway.example:8741 <one-time-code>
mobius
```

`mobius pair` saves and selects the endpoint together with the token returned by the gateway; no
environment variable is needed for self-hosted gateways. A remote terminal opens an existing
gateway chat or, on an empty gateway, the selected Bot's persistent conversation. It has no
project workspace. `/new` or `/workspace <gateway-path>` selects a project chat explicitly.
If the gateway is already running, create another code with `/pair` from an authenticated terminal
or **Gateway → Pair another device** in an Apple client.

If your gateway's hosting service requires additional WebSocket admission, set both
`MOBIUS_GATEWAY_BEARER_ENDPOINT` to its exact `wss://` endpoint and
`MOBIUS_GATEWAY_BEARER_TOKEN` to the service-issued bearer. The CLI sends this credential only
in that endpoint's WebSocket upgrade header, including pairing and reconnects. Selecting another
gateway sends no admission credential. Neither value is saved with paired gateway credentials.
`MOBIUS_GATEWAY_TOKEN` remains the separate per-device gateway token.

WebSocket pairing and reconnects also establish an inner ML-KEM-768 TLS 1.3 channel pinned
to the gateway key embedded in the pairing code or saved device token. Hosting
relays can see the admission header and traffic metadata but cannot read gateway
frames. Older WebSocket credentials require a fresh pairing code; there is no
plaintext fallback. Direct remote TLS also requires standalone ML-KEM-768 and authenticates the gateway with its ML-DSA-65 hostname certificate.

Obtain and renew the admission credential through your hosting service; the CLI does not sign
in to the service or refresh its sessions. A service account session may authorize more than
gateway access and expires independently of the paired device token. Use your own session, keep
it in your secret environment rather than command arguments or URLs, do not share it as a pairing
code, and clear `MOBIUS_GATEWAY_BEARER_TOKEN` after use.

If local state already exists without a saved CLI token, stop the gateway and run the supervised
pairing flow in another terminal:

```sh
mobius-gateway exit
mobius-gateway connect
mobius pair tcp://127.0.0.1:8741 <one-time-code>
```

Closing the terminal interface on a chat with messages prints how to reopen it:

```sh
mobius resume <chat-id>
```

Run one task file without the TUI:

```sh
mobius run task.md
mobius run @builder task.md
# From a source checkout:
cargo run -p mobius-cli --bin mobius -- run task.md
```

Register a chat provider once, either through `mobius` or `mobius-gateway register-provider`.
The gateway creates one built-in Bot, `@mobius`, using the same default composition as new Bots,
which `mobius run task.md` selects automatically. On a fresh setup it starts with code-mode shell
and file tools, context compaction with model-requested handoff, and subagents. Its full-access
policy allows host filesystem and network access without approval prompts.

Commands run in the selected local conversation workspace. An explicit Bot handle selects that
Bot and its saved settings. If the selected Bot requires approval, the headless run stops.

Manage the gateway extension catalog without creating or opening a chat:

```sh
mobius extensions
```

The same lifecycle screen is available as `/extensions` from an idle chat. Installation accepts
a GitHub tree or HTTPS Git URL. Git checkout at `github.com:443` accepts conventional TLS. Other Git hosts must support post-quantum key exchange. Update, uninstall, and digest-bound hook trust operate on the selected installed extension.

`/login` is the single provider setup path. It opens the guided provider screen, where API keys
can be pasted into a masked field, the environment variable declared by the provider manifest is
used when the field is empty, and device-login providers show their login flow. There is no
separate environment-name setting. Setup covers the built-in manifests compiled into both the
gateway and CLI; injected `ModelRouter` entries are library-only. The final page confirms the
provider's model and reasoning choice and updates the Bot that owns the current chat. `/bot` opens
the same Bot-owned capability and approval-policy editor without creating per-chat configuration.
Required gateway capabilities remain visible but cannot be deselected.
Secrets are sent directly to the gateway and never returned to the CLI.
`/gateway` lists saved endpoints and opens a second page to pair a new endpoint; reconnect and
delete act on the selected saved gateway. Explicit endpoint or token environment variables make
that screen read-only until they are unset.

API-key providers use their standard environment variables:

```sh
export OPENAI_API_KEY=...
export ANTHROPIC_API_KEY=...
export DEEPSEEK_API_KEY=...
export MOONSHOT_API_KEY=...
export MISTRAL_API_KEY=...
export OPENROUTER_API_KEY=...
export A2AGENT_API_KEY=...
export TINKER_API_KEY=...
export TRUSTEDROUTER_API_KEY=...
export LITELLM_API_KEY=...
export MARTLLM_API_KEY=...
export AIAPI_NETWORK_API_KEY=...
export INFER_API_KEY=...
export ATLASCLOUD_API_KEY=...
```

The CLI stores only an owner-readable selected endpoint and endpoint-token map at
`~/.mobius/gateway-tokens.json`. `MOBIUS_GATEWAY_TOKEN` overrides the saved token explicitly;
`MOBIUS_GATEWAY_TOKEN_FILE` changes the account-file path.

## Terminal contributions

The TUI is a thin subscriber to the framework capability catalog:

- Capabilities own their commands, status widgets, references, and capability-specific rendering.
- `/` opens both CLI shell commands and commands contributed by framework capabilities.
- `$` references are contributed by the Extensions middleware.
- `@` workspace-file completion is available for a local plaintext gateway; TLS gateways do not
  scan similarly named paths on the client machine.

The CLI owns only shell lifecycle and presentation commands: `/help`, `/gateway`, `/extensions`,
`/bot`, `/login`, `/pair`, `/profile`, `/events`, `/new`, `/clear`, `/rename`, `/pin`, `/unpin`,
`/reassign`, `/attach`, `/delete`, `/files`, `/diff`, `/branch`, `/queued`, `/status`, `/interrupt`,
`/attention`, `/conversation`, `/workspace`, and `/exit`. Capabilities contribute commands such as
`/memory` or `/tasks`, so the menu changes with the
installed gateway capabilities. The gateway always contributes `/resume` as the saved-chat picker;
it lists chats across every workspace. Bot → Conversations opens the same chats grouped by Bot.

The Nord-themed TUI uses the full terminal. Type in any picker to filter it. The mouse wheel and
Page Up/Page Down scroll the chat; Page Up at the oldest loaded event fetches earlier history.
Up/Down and Ctrl-P/Ctrl-N navigate composer history.
`/files` downloads the selected chat file without overwriting an existing local file; Delete in the
file picker removes it from the gateway after confirmation.

In the chat, drag to select and copy while retaining wheel scrolling.
With an empty composer, Shift+arrows extend selection. Ctrl-Y copies the selection, focused entry,
or latest assistant response; Ctrl-C copies a nonempty selection and otherwise keeps its interrupt
behavior. Esc clears selection; Ctrl-End clears it and follows new output. Selection pins the
displayed revision while streaming continues, and copied prose excludes soft wraps and gutters.
Whole-entry copies preserve original Markdown tables; partial table selections copy displayed
logical text, not reconstructed table cells.

Your prompts have a padded, shaded background. The composer also leaves space inside its border
when the terminal has room. Tool calls sit flush left in muted text. Adjacent calls fold
into one row showing the count and the latest call’s label. Click the run to list one call per row,
then click a call to show its full payload. Alt-Enter with an empty composer toggles the focused or
latest tool. The `möbius · ready` status line shows how many background commands are running in
this chat. Press Ctrl-G to inspect running commands and recent results in a popup; Esc returns to
your draft. Completion notices are not chat messages on screen, but remain in historical snapshots.
Folding does not delete stored history.
Copying a full entry retains its payload within the transcript loading bounds. Tables allocate
columns by content and use record layout when narrow.
Streaming reasoning is marked by the sand-gold ThinkingSand moon. It rests when the reasoning
finishes. Set `MOBIUS_REDUCED_MOTION=1` (or `true`/`yes`) before launch to keep the moon and other
progress marks still. Redraws coalesce during streaming without delaying text in a queue.

Clipboard work runs off the render thread. SSH uses a bounded OSC 52 request (up to 100,000 UTF-8
bytes), including tmux passthrough. The CLI reports this as requested, not confirmed, because the
terminal can reject it. Native historical snapshots retain terminal-native selection.

While a turn works, the row above the composer shows what it is doing and for how long. A running
command shows its newest output lines under the chat until it finishes. An
approval request appears as a card: Up/Down and Enter choose, a digit picks a choice at once, and
typed text denies the request with that text as the reason. An open question from the Bot appears
under the chat with numbered answers; on an empty composer a digit answers it. If the gateway
disconnects, the CLI keeps unsent text in the composer and reconnects to the same chat once the
gateway answers again.

`/diff [unstaged|staged|committed]` opens a full-screen diff browser. The left pane lists
changed files; the right pane shows the selected file with syntax highlighting, old/new line
numbers, and red/green changes. Tab switches panes, Up/Down or J/K navigate, Page Up/Page Down
scroll a page, Left/Right scroll long lines without wrapping, and `[`/`]` jump between hunks.
Click a file to select it, or use the mouse wheel over either pane. Narrow terminals show the
focused pane only. Esc returns to the chat without changing the draft. Mouse capture stays on
in this browser; use your terminal's selection modifier for native drag-to-copy.

Sandboxing runs on the gateway host and fails closed when its platform sandbox is unavailable.

## Transcript UI regression checks

From a source checkout, with Python 3.11+ and tmux available:

```sh
cargo build -p mobius-cli -p mobius-gateway --locked
python3 crates/mobius-cli/tests/ui/transcript_reader.py /tmp/fresh-reader-evidence target/debug
python3 crates/mobius-cli/tests/ui/tool_tail.py /tmp/fresh-tail-evidence target/debug
```

Use fresh evidence directories. These scenarios start isolated gateways with deterministic local
providers and drive the real CLI. They retain terminal traces and binary hashes, test compact and
expanded tools, Unicode selection, OSC 52 source copying, scrolling, resize and streaming, and
check that late background output cannot resurrect a completed command's transient tail.

## License

Licensed under [Apache-2.0](LICENSE). See [NOTICE](NOTICE) for upstream attribution.
