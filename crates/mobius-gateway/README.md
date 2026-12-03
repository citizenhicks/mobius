# möbius Gateway

`mobius-gateway` is the headless möbius runtime: it runs the agents and serves every
paired client. This guide covers [installing](#install), [pairing](#set-up-and-pair),
[state and security boundaries](#state-and-security-boundaries), and
[day-to-day operation](#dashboard-start-and-stop). Every setting is in the
[configuration reference](CONFIGURATION.md); Bots, routines, and memory are in
[Bots and context](BOTS.md).

## What the gateway owns

One process owns machine
credentials, usage, durable Bot profiles, Bot routines, and chats
with a configurable resident-session limit (32 by default). Every conversation belongs
to exactly one Bot. Project chats own their canonical workspace and transcript; each Bot also
has one persistent conversation without a project workspace. The
Bot owns its model, reasoning, capabilities, approval policy, extensions, and
prompt. The terminal, iPhone, and iPad clients can independently open different
conversations or subscribe to the same one.
Bots store enabled optional middleware IDs and generic scalar settings. The gateway advertises
the ordered middleware catalog plus integer and select control schemas, so terminal and iOS
clients render new middleware and settings without capability-specific code. New Bots enable
attachments, artifacts, Intelligent UI, questions, subagents, voice, compaction, and memory
by default; tasks, workspace instructions, extensions, image generation, and computer
control start disabled. Project chats install
sandboxing and workspace tools; project-free chats expose file and image reads under the same sandbox policy, including
skill guides, while commands and file mutations remain unavailable. All chats use turn steering
and durable sessions. Only the canonical Bot conversation
installs the mandatory Persistent Chat middleware and its routine, subscription and internal
event tools. Routine runs, forks and subagents cannot inherit that middleware.
The shared `message_chat` tool sends queued or steering messages, interrupts a selected turn,
or creates a new project chat when given a workspace and its first task. `list_chats` includes
the active turn ID for interruption. Saved session hooks use the same message/interrupt protocol.
New gateways use Full Access as their Bot-creation default; saved policies remain explicit.

### Compaction, tasks, and memory

Compaction saves a plaintext working checkpoint and continues the same chat with
a fresh context. The default 250,000-token threshold is clamped to leave response
space on smaller models. Preparation restricts tools to checkpoint writing and
preserves the current context if it fails. The optional **Allow model-requested
compaction** setting also exposes `new_context` for early resets; it defaults to Off.
Idle compaction, on by default, also compacts a large chat a few minutes after its last turn.
Original messages and tool results remain available through `search_memory` and `read_memory`,
which also cover memory pages.

Tasks remain independently optional and restore their durable list across compaction.
Memories remain separate from the chat-local handoff checkpoint.

## Install

Install the gateway with Homebrew, or install `mobius-cli` for both commands:

```sh
brew tap citizenhicks/mobius
brew trust citizenhicks/mobius
brew install mobius-gateway
# Both commands: brew install mobius-cli
```

Cargo remains available with `cargo install --locked mobius-cli`.

`mobius-gateway reset-bot-defaults` stops the gateway and reapplies the shipped Bot-creation
template while preserving providers, credentials, installed extensions, Bots, conversations, and
workspaces. Start the gateway again after the command completes.

The `mobius-gateway` crate is the runtime library used by those binaries.

## Computer control

Enabling **Computer control** on a Bot downloads its pinned Node, Playwright, and
Chromium runtime once. This works with Cargo-installed binaries and the native app.
The runtime is stored beside gateway state, normally in
`~/.mobius/gateway-runtimes/computer-control`, outside the credential directory.
Setup finishes before the Bot is saved; failed downloads can be retried by enabling
the capability again. Linux hosts need Chromium's system libraries and Bubblewrap.
`MOBIUS_COMPUTER_RUNTIME` can select an administrator-provided runtime instead.
System executables, offline resources, proxy/CA and launch policy are configurable;
see the [complete configuration reference](CONFIGURATION.md).

### Linux desktop

While the gateway is stopped, `set-desktop --enabled true` enables gateway-owned
headed Chromium on Linux with one persistent profile. Linux needs TigerVNC,
xauth and setpriv (util-linux); Openbox, tint2, feh, xterm and pcmanfm are optional
configurable applications. The gateway serves stock noVNC to the Mac and
iOS apps over a dedicated authenticated encrypted connection. There is no GUI
Office installation. The desktop has a logo wallpaper, status bar and app rail;
closing Chrome leaves Terminal and Files available. Restricted Bots with network access are refused
while the shared browser is enabled; Full access and no-network policies remain
available. Takeover cancels and drains all gateway sandbox execution before
enabling input. Worker resets retain the browser, and their first evaluation
observes without executing code. Portable backups omit the desktop profile.
Passwords and verification codes work; passkeys and Touch ID forwarding do not.

Browser state survives compaction. An overall evaluation deadline, cancellation, reset,
or runtime restart loses interpreter state. Action timeouts can retain state; follow the
reported status and never automatically repeat an uncertain action.

### macOS

On macOS the gateway coordinates the existing app's CEF tab over a scoped Unix
DevTools broker. The app renders the chat's assigned tab; it does not launch a
separate native Chrome window. One **Bot's computer** action opens the selected
browser or remote desktop surface.

On macOS 26+, the native desktop app adds voice and native computer control.
It shares the gateway's chats and workspaces and leaves background tasks running
when closed. Its source is in [`apps/macos`](../../apps/macos/). Native control uses the same authenticated connection and requires
**Allow Mac control**, macOS Accessibility and Screen Recording access, and the
Bot's **Full access** policy.

## Embedding the server

Library hosts should signal shutdown through `GatewayServer::serve_until` and
await its return. The server closes connections, finishes routine dispatch, and
shuts down resident sessions, including active routines.
Dropping the serving future is not a graceful-shutdown boundary.

## Set up and pair

Initialize and pair the default gateway:

```sh
mobius-gateway init
```

**Quick Connect** is selected by default. It starts an account-free Cloudflare
Quick Tunnel, captures its temporary `trycloudflare.com` address, and displays
both the public `wss://` endpoint and local `tcp://127.0.0.1:8741` endpoint with
one ten-minute, one-use pairing code. No Cloudflare account, domain, route, or
connector token is required. The address changes whenever the gateway restarts,
so use the advanced stable-hostname option for a durable endpoint. Once a client
pairs through either endpoint, `connect` returns and the gateway keeps running in
the background. Run `mobius-gateway connect` later to advertise a fresh code while
the gateway remains running.

### Encrypted channel

Every WebSocket connection requires the `mobius-wire-3-pq` subprotocol and TLS 1.3
with standalone ML-KEM-768 key exchange and AES-256-GCM inside the WebSocket. Pairing codes and device tokens contain
the SHA-256 pin of the ML-DSA-65 signing public key (DER SubjectPublicKeyInfo,
`m2.<pin>.<secret>`); the client and gateway exchange role-specific HMAC-SHA-256 proofs bound to the TLS exporter. A fresh device token is issued inside the mutually authenticated channel on pairing. Stored token digests are authentication secrets and require the same protection as tokens. Pairing, commands, files, events,
and authentication are encrypted between the client and gateway, including through
a TLS-terminating relay. The relay still sees upgrade credentials and traffic metadata.
The gateway's owner-only private identity file is a sibling of its authentication
file with the `.channel-ml-dsa-key` extension (`auth.channel-ml-dsa-key` by default); keep it
with gateway state. Older clients must update and obtain a fresh trusted pairing code for the new gateway identity.
Direct loopback TCP uses a separate local transport. Direct TLS terminates at the gateway.

### Stable Cloudflare hostname

For the stable-hostname option, enter the intended hostname and connector token.
möbius starts the connector first and waits for pairing; you can then publish the
hostname to `http://127.0.0.1:8741` in Cloudflare without the missing-route
failure aborting setup. möbius stores the token in an owner-only file outside
`gateway.toml` and starts `cloudflared` with `--token-file`. The gateway owns the
tunnel. Its standalone archive, the CLI archive that includes it, and the macOS
app that embeds it all ship the same [pinned helper](scripts/bundle-cloudflared.sh).
Source and `cargo install` builds require `cloudflared` beside the gateway
executable or on `PATH` to open a tunnel. The gateway also prints a copyable `mobius-pair:wire-3` setup code containing
only the public endpoint and short-lived möbius pairing code. It prefills the
Apple pairing form for confirmation and never contains the Cloudflare token.

If the selected state directory already exists, interactive initialization asks
for explicit confirmation before stopping the old gateway and deleting its
configuration, chats, providers, and paired devices.

For non-interactive setup, keep the token in an owner-only file and use:

```sh
mobius-gateway init \
  --cloudflare-hostname mobius.example.com \
  --cloudflare-token-file /private/path/tunnel-token
mobius-gateway connect
```

### Direct TLS

The listener requires TLS 1.3, standalone ML-KEM-768, ML-DSA-65 and AES-256-GCM. HTTPS watch hooks on this port use the same profile by default. Provide an ML-DSA-65 server key and a PEM bundle ordered from the hostname certificate through each ML-DSA-65 issuer to the root CA. Each client must trust that root independently. Set `SSL_CERT_FILE` to an operator-provisioned PEM trust bundle on Rust clients.

Plaintext listeners and clients are restricted to loopback. An iPhone, iPad,
or another machine therefore needs a routable TLS endpoint with a
trusted certificate whose hostname matches that endpoint:

```sh
mobius-gateway init --listen 0.0.0.0:8741 \
  --tls-cert /absolute/path/fullchain.pem \
  --tls-key /absolute/path/private-key.pem
mobius-gateway connect --endpoint tls://gateway.example:8741
```

Webhook senders can negotiate HTTP/1.1 with ALPN and X25519MLKEM768 on the same port, using the same ML-DSA-65 identity and chain. The listener selects standalone ML-KEM-768 whenever the sender offers it. Hybrid connections enter the HTTP watch-hook handler. Gateway pairing, commands and upgraded channels require pure TLS.

Model APIs, provider login and managed Live use the configured provider’s HTTPS endpoint with hostname and CA verification. Model operations offer standalone and hybrid ML-KEM and can negotiate conventional TLS 1.3 or 1.2. Generic URL tools, downloads and other Git origins require TLS 1.3, AES-256-GCM and standalone ML-KEM-768 or X25519MLKEM768. Either exchange accepts a verified ML-DSA-65, RSA or ECDSA identity. Git checkout at exactly `github.com:443` and the two lockfile-pinned Playwright tarballs at `registry.npmjs.org:443` may use conventional TLS with public CAs. The npm client refuses redirects and verifies SHA-512 integrity. [Tested endpoints](../../README.md#provider-compatibility)

### Pair a device

On iPhone, iPad, or Mac, choose **Use your own gateway** and enter the displayed
**Gateway address** and **One-time code**. On another terminal client, run the
displayed `mobius pair` command. Pairing consumes the code and returns a unique
bearer token; Apple clients keep it in Keychain and `mobius` keeps it in its
owner-only gateway account file. Later connections use that token, not the
one-time code.

To add another device while the gateway is already running, an authenticated
Apple client can open **Gateway → Pair another device → Create one-time code**;
an authenticated terminal client can run `/pair`. `mobius-gateway connect` is
the host-side recovery flow for a stopped gateway.

## State and security boundaries

By default, owner-only state is stored under `~/.mobius/gateway`. Set
`MOBIUS_GATEWAY_STATE_DIR` or pass `--state-dir` to use another location.
Bot profiles and routine history share `bots.sqlite3`; session checkpoints and
journals use a separate database. Unsupported configuration and database versions
are rejected, not migrated or reset automatically. Back up state before upgrading.
On Linux, run the gateway account without permitted or ambient capabilities;
Bubblewrap rejects a non-root caller that retains them. Hosts that allow user,
PID, mount, and network namespaces but forbid mounting procfs inside a child PID
namespace can set `execution.procfs_mode = "empty"` in `gateway.toml`. This keeps PID isolation
and mounts an empty `/proc`; the default `private` mode mounts a private procfs.
Provider credential APIs are write-only and never return stored secret values.
Protected execution uses Seatbelt on macOS and Bubblewrap on Linux and fails closed if
the selected sandbox is unavailable. Commands receive the execution's private temporary
directory in `$TMPDIR`, shared across calls; workspace isolation confines file tools and
protects sibling temporary files.
Full-access file tools and shell commands can use the host filesystem; shell commands also
receive network access. They can access gateway state, TLS credentials, stored provider
credentials, and any other files or services available to the gateway account.
The configured-model catalog and Bot-creation template live in gateway configuration.
The first configured model becomes the template default. A Bot copies that template when it is
created and remains the authoritative owner of its runtime recipe. A conversation checkpoint stores
only its workspace and Bot identity, so reopening any of that Bot's conversations uses the current
Bot profile without coupling unrelated Bots or workspaces.

Operators can set `MOBIUS_GATEWAY_DEFAULT_DECISION_ROUTE` on the gateway process
to the route ID of an advertised decision model. New chats can then use Auto for
Bot and folder selection. A saved Auto routing choice, including Off, takes
precedence across restarts.

## Extensions

The gateway also owns the extension catalog. Clients may install a standalone
Agent Skill or OpenAI plugin from a smart HTTPS Git origin. Private checkout credentials are scoped to the original HTTPS origin and removed from the stored source. Packages
are stored as content-addressed snapshots and remain inactive until selected for
the Bot-creation template or a Bot. Executable plugin hooks require explicit review for
the installed package digest. Update and uninstall require deactivation first;
per-workspace plugin data under `.mobius/extensions` is retained.

## Register a provider from automation

Automation may register an API-key provider by its ID (`openai_socket`, `anthropic`,
`deepseek`, `kimi`, `mistral`, `openrouter`, `a2agent`, or `responses`) with a direct
credential read from bounded standard input, keeping the key out of arguments and
URLs. For example, OpenRouter:

```sh
printf %s "$OPENROUTER_API_KEY" | mobius-gateway register-provider \
  --provider openrouter --model MODEL \
  --models-json '[{"id":"MODEL","reasoning_efforts":["medium","high"],"default_reasoning":"medium"}]' \
  --web-search live --credential-stdin
```

A trusted OpenRouter-compatible connector can instead remain credentialless:

```sh
mobius-gateway register-provider --provider openrouter --model MODEL \
  --models-json '[{"id":"MODEL","reasoning_efforts":["medium","high"],"default_reasoning":"medium"}]' \
  --web-search live \
  --base-url https://connector.example/v1 --credentialless
```

The command authenticates over the running loopback gateway, is idempotent, and
prints the provider ID, such as `{"provider":"openrouter"}`, on success.
Credentialless mode is rejected for the direct OpenRouter endpoint and for
providers that do not advertise it.
A provider catalog change is rejected when it would invalidate a Bot profile or
the Bot-creation template. Register the replacement under a new instance, move
affected Bots and defaults explicitly, then remove the old instance.

## Dashboard, start, and stop

On macOS or Linux, open the live dashboard or gracefully stop the configured
gateway from another terminal:

```sh
mobius-gateway
mobius-gateway provider
mobius-gateway exit
```

The no-command form starts the gateway in the background when needed, then
shows every paired device, chat, and Bot with active entries first, plus configured
providers, editable defaults, and usage. Use Tab plus the arrow, page, or mouse
wheel controls to scroll device and chat history. In Devices, press `u` or
Delete and confirm to unpair the selected device; the dashboard cannot unpair
its own credential. Press `p` for provider setup, `r` to refresh, Enter to open the
selection, or `q` to leave without stopping the gateway. `provider` opens the same provider setup
directly. These views use this machine's saved gateway pairing.

Exit verifies the gateway's locked process record before sending
SIGINT and waits up to five seconds for shutdown.
`serve --background` starts a detached process on macOS or Linux and returns
only after the serving loop finishes initialization and publishes its locked process record. Foreground `serve`
continues to run until interrupted. Use `serve --background` for ordinary
restarts after at least one client is paired.

Gateway startup reuses a running release at the same or a newer version. When
the starting gateway executable is newer, it gracefully stops the old process
and starts a fresh one with the existing configuration, chats, and pairing state.
CLI autostart and the dashboard use this same version check.

## Release contracts

Storage-3 is a clean cutoff. A gateway with storage-2 cannot open a storage-3 volume, and this release refuses storage-2. Provision the new state and pair devices before directing traffic to it. A rollback requires the matching binary and its matching pre-cutover volume.

The public contracts are **wire-3** for gateway communication and **storage-3**
for durable state. The frame carries the numeric `wire` field. Wire covers the
encrypted WebSocket and direct connections, gateway operations and events,
and the Mobius-owned interfaces used by clients, relays and provider adapters.
A provider's upstream API version is independent.

Storage covers gateway configuration, chat specifications, Bot catalogs and run
history, checkpoints and journals. A mismatched store must be rejected before
writers start. Keep the independently openable stores identifiable.

Assign each number once during release preparation. Feature commits record a
pending break and the released peer or store that would fail. Use a disposable
state directory for development builds with a pending break. Keep Wire when old
and new peers can use their shared operations in both directions. Advertise new
operations before use and send optional events only to interested connections.
Keep Storage when existing state retains its meaning and older writers are safe.
A release can change either, both or neither. Check the previous released
artifacts against the candidate, including refusal before writes for an
incompatible store. Pre-1.0 runtimes implement only the current pair.

An error notice with a `reply_retry` field advertises `retry_reply` for its specific
failed model step. The authenticated client submits the step ID with a fresh
submission ID. The session claims the checkpoint before starting the model.
A subsequent failed attempt links to the previous step through `retry_of`.

Version 0.17.24 requires wire-2 because a Bot catalog can contain the new
`cross` and `pill` shapes. Storage-2 covers these persisted shapes and the
saved `failed_reply` checkpoint field. Clients and gateways must upgrade together.

To convert a stopped 0.17.23 gateway, first verify an independent backup of its
entire state directory. Work on a copy. In `gateway.toml`, change the top-level
`storage` from 1 to 2. For each existing `bots.sqlite3` and `checkpoints.sqlite3`,
verify its `PRAGMA application_id` is `0x4d424254` (Bots) or `0x4d424350`
(checkpoints) and its `PRAGMA user_version` is 1, then set
`PRAGMA user_version = 2` in that database. Preserve all other files and records.
Run `mobius-gateway check-config --state-dir <copy>` with 0.17.24 and verify the
gateway starts and opens the expected Bots and sessions before switching state.
To roll back, stop the gateway and restore the complete 0.17.23 backup.

Authenticated clients may send `set_notifications` with a request ID and a `disabled` array
containing `sessions` and/or `bots` to suppress unsolicited catalog updates. An empty array
restores them. Preferences last for that connection; initial and recovery `ready` snapshots,
explicit responses, approvals, and session events remain mandatory. Provider command clients
use these exclusions while awaiting their responses.

`ready` and `gateway_configured` carry `revisions`, a content hash of each `config`, `bots`,
`sessions`, and `harnesses` section. Each connection receives only the sections it does not already hold: those
equal to what it last received, or to the `known` revisions and `skip` list of the optional
`catalog` hint in its `authenticate`, arrive empty and are named in `omitted`, so a client keeps
its own copy of them. A Bot catalog broadcast the connection already holds is not repeated, and
unsolicited session catalog updates arrive as `sessions_changed`: the whole ordered catalog,
unchanged chats as bare IDs, with the new `revision`. `select_session` selects a chat for file,
history, and workspace requests without replay or live events.
`get_git_diff` with `totals: true` answers `git_diff_totals` with Git's own `--numstat` line counts
(untracked files included for the unstaged scope), not the size-limited display diff.

Full session request queues reject new external work with `server_busy` before accepting it;
clients may retry that rejection with backoff. Internal shutdown, accounting, and routine
delivery still wait for capacity. Each frame write has a 30-second deadline; failed or cancelled
writes invalidate the client writer, and server write failures close the connection. Reconnect
using the last received sequence; do not blindly resubmit a mutation after losing its response.
Immutable agent-event frames share their validated JSON bytes across replay and subscribers.
The replay budget charges both event data and cached bytes; an event that exceeds that budget
is delivered live and remains recoverable from the durable journal.

## Recover access

If every client token is lost, stop the gateway and run the supervised pairing
flow again; existing paired clients remain valid:

```sh
mobius-gateway exit
mobius-gateway connect # add --endpoint tls://HOST:PORT for TLS
```

## Automations

Each Bot can schedule a prompt or watch an event. The gateway owns the timer and
runs the automation while the clients are offline. A rule can answer in the Bot
conversation, an owned chat, or a fresh workspace run. A direct delivery queues
one report turn. Its details show Delivered once the gateway admits it, and its
reply appears in the destination chat. Fresh runs keep their transcripts in
routine history. Routine instructions are owner-only under the gateway state
directory. With no clients
and no active routines, the gateway exits after the configured idle interval (72 hours
by default). `mobius-gateway set-runtime --idle-exit-seconds SECONDS` changes that interval.
Stopping it manually also stops routine work; cron occurrences are not replayed after
restart, and intervals catch up at most one overdue occurrence.

An operator process on the gateway machine can record a custom event for a Bot, with JSON
evidence on standard input; the Bot's subscriptions select it by name:

```sh
journalctl -n 20 -o json | jq -s . | mobius-gateway emit --bot BOT_ID --name auth-log
```

In the Watch editor, choose a source tile and enter the event name. The selected
tile has a checkmark, and its settings appear below the tiles. A paired client can
reserve a receiver for one hour. For **Local script**, run the command on the gateway machine
(`mobius-gateway emit --bot BOT_ID --name NAME --receiver SETUP_ID`). A verified
sample appears automatically, including the event name, a bounded preview, and
whether the filters matched. The draft makes no model calls.

Gateways with HTTPS ingress also offer **GitHub**, **AgentMail**, and **Custom webhook**.
For AgentMail, paste the signing secret from the sender. For GitHub and Custom webhook,
copy the generated secret to the sender. Send a sample to the displayed URL. Templates describe the authentication,
retry identity, challenge, event type, and signing format in data. Custom wire
configurations accept bearer, static header, HMAC-SHA256, or opt-in query token
authentication. Payload fields use JSON Pointers. Filters are exact matches, and
selected fields can be projected into a smaller report.

Creating the automation adopts the prepared receiver and credentials in the same
transaction. The sender can keep using the address it tested. A watch can also be
connected from its menu after creation. Direct TLS and the
gateway's configured public HTTPS tunnel accept producer connections. Each
credential addresses one watch. For example, a CI job can send its saved JSON
evidence with a delivery key stable across retries:

```sh
curl --fail-with-body "$MOBIUS_HOOK_URL" \
  -H "Authorization: Bearer $MOBIUS_HOOK_SECRET" \
  -H "Idempotency-Key: $DELIVERY_ID" \
  -H "Content-Type: application/json" --data-binary @result.json
```

HTTP admits up to 512 KiB, including chunked bodies. It normalizes JSON, structured
JSON media types, form data, text and XML. The model receives at most 12 KiB of
projected evidence. A matching watch accepts 30 new events per hour. Filtered and
paused deliveries acknowledge without queuing work. A full delivery backlog returns
503, and conflicting delivery keys return 409. The connection view shows the last
ten admission outcomes. A verified request to the receiver path with `/test`
appended returns 204. External evidence has read-only report authority, including
when the watch starts a fresh workspace run.

Choose one Bot in New Chat. Each chat has one Bot, one Agent checkpoint, and one
workspace. See [Bots and context](BOTS.md) for history recovery, routine ownership,
context boundaries, memory, task lists, and subagents.

## Storage and telemetry

The gateway enforces no storage limit of its own. An optional telemetry
collector owns upload admission; `telemetry add --upload-admission` enables this
check on one POST collector. Before accepting upload bytes, the gateway reports the
requested size and a fresh storage snapshot, then relays its decision. Collector
failures reject only that upload with a retryable error. Screenshots and artifacts
bypass admission. This is a logical allowance: concurrent uploads and generated
files can exceed it, and the filesystem still has its own capacity.

`set-runtime --storage-limit-bytes BYTES` sets an informational content allowance
for reports; `--clear-storage-limit` removes it. Connected apps can inspect
storage usage and selectively purge uploaded, generated, or screenshot files while
keeping chat history.

Paired storage requests share one bounded measurement and reuse its result for up
to five seconds. Upload commits, purge, workspace edits and catalog changes
invalidate that result. Telemetry snapshots and upload admission measure fresh usage.

Outbound telemetry is disabled until a destination is configured. Operators can use
`mobius-gateway telemetry ready` to verify authenticated local readiness and read
collector delivery status without waiting for an outbound report. It fails when
the gateway is stopped or authentication fails; it does not start the gateway.
Use an external connection check as well when verifying a hosted route.

Operators configure collectors with
`mobius-gateway telemetry add --id ID --url HTTPS_URL --sections activity,storage`
and `mobius-gateway telemetry list` or `telemetry remove --id ID`. An endpoint can
request sections (`activity`, `usage`, `runs`, `storage`, `resources`, `context`) and
committed hook-event kinds. `context` reports the last input-token breakdown for up
to 64 recent chats; it contains counts, not message text. The gateway sends the
chosen sections plus envelope metadata; a hosted gateway
may have a destination configured by its host. Bearer credentials are read from an
environment variable or owner-only file and never returned in the endpoint report.
