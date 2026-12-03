<p align="center">
  <img src="assets/MobiusMark.svg" width="14%" align="middle" alt="möbius logo">&nbsp;
  <img src="assets/screenshots/macos-dark.png" width="82%" align="middle" alt="The möbius macOS app: a chat beside its diff, with other chats in the sidebar">
</p>

<h1 align="center">möbius</h1>

<p align="center"><strong>An open-source runtime for coding agents.</strong></p>
<p align="center">A Rust framework, a gateway that runs your agents, a terminal client, and a native macOS app.<br>Run it on your own machine and pick up the same conversation from your Mac, terminal, iPhone, or iPad.</p>

<p align="center">
  <a href="https://github.com/citizenhicks/mobius/actions/workflows/ci.yml"><img src="https://github.com/citizenhicks/mobius/actions/workflows/ci.yml/badge.svg?branch=main" alt="Rust CI"></a>
  <a href="https://crates.io/crates/mobius"><img src="https://img.shields.io/crates/v/mobius" alt="mobius crate version"></a>
  <a href="https://github.com/citizenhicks/mobius/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue" alt="Apache 2.0 license"></a>
</p>

<p align="center">
  <a href="#benchmark">Benchmark</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#embed-the-framework">Embed</a> ·
  <a href="#work-on-this-repository">Contribute</a> ·
  <a href="https://mobius.thinkingsand.dev/how">User guide</a> ·
  <a href="https://docs.rs/mobius/latest/mobius/">Rust API</a>
</p>

## What is in this repository

| Crate | Path | What it is | Use it when |
| --- | --- | --- | --- |
| [`mobius`](https://crates.io/crates/mobius) | `crates/mobius/` | The agent framework: one session and its model and tool loop, with pluggable models, sandboxes, storage, and capabilities | You are building your own agent or frontend in Rust |
| [`mobius-gateway`](https://crates.io/crates/mobius-gateway) | `crates/mobius-gateway/` | The headless server that runs the agents: pairing, Bots, chats, and scheduled routines | You are hosting agents for one or more clients |
| [`mobius-cli`](https://crates.io/crates/mobius-cli) | `crates/mobius-cli/` | The `mobius` terminal client, packaged with the `mobius-gateway` executable | You want to use möbius in a terminal |
| `mobius-desktop` | [`apps/macos/`](apps/macos/) | The native macOS app (Rust and GPUI), shipped as a signed app, not on crates.io | You want to use möbius on a Mac |

The iPhone and iPad app connects to the same gateway and is maintained separately.

## Transport encryption

| Connection | Key exchange and peer authentication |
| --- | --- |
| Möbius client ↔ gateway, through a relay | TLS 1.3, standalone ML-KEM-768, and a paired ML-DSA-65 public key. The relay forwards encrypted records. Pairing, login, chat, remote desktop and gateway-carried audio share this channel. |
| Möbius client ↔ direct TLS gateway | The same pure profile with a hostname-verified ML-DSA-65 certificate chain and an independently installed CA. |
| Gateway ↔ model API, OAuth endpoint or provider WebSocket | Offer ML-KEM-768 first and X25519MLKEM768 second. Both require a hostname-verified ML-DSA-65 certificate chain and ML-DSA-65 handshake signature. |
| Incoming third-party HTTPS webhooks | One ML-DSA-65 identity serves the port. The listener chooses pure when offered. Hybrid is available only to HTTP/1.1 webhook senders. |
| Other Rust-managed external HTTPS, including extension Git checkouts | Use the same external profile. Extension installation requires a compatible smart HTTPS Git origin. The computer runtime’s npm and Playwright installers also require a compatible HTTPS download source. |
| Known hosted WSS relays and managed Live signaling | Rust requires pure or hybrid ML-KEM and accepts a public CA signature on the approved platform origin. iOS uses system TLS 1.3 for its outer WSS and account HTTPS. It refuses redirects but cannot enforce a PQ group there. The paired channel inside a relay stays pure. |
| Apple sign-in, APNs and platform control APIs | Apple identity tokens use RS256. Apple client and APNs provider tokens use ES256. Managed hosting and tunnel control APIs use platform HTTPS, whose group and signature can be classical. |
| Direct WebRTC call media | WebRTC negotiates its own DTLS-SRTP session with the media provider. It has no Möbius PQ guarantee. |
| Local operator TCP and stored data | Local TCP uses an operator credential on loopback. Transport encryption ends at each application endpoint. Disk, backup and operating-system protections have separate owners. |

Both TLS profiles require TLS 1.3 and AES-256-GCM with SHA-384. Pure removes elliptic curves and RSA from both key exchange and peer authentication. The external hybrid combines X25519 and ML-KEM for key exchange. Both modes authenticate with ML-DSA-65 outside the listed platform exceptions. A classical-only certificate ends the handshake before the client sends a credential. A new remote session on either gateway transport proves knowledge of the pairing credential in both directions using HMAC-SHA-256 over that session's TLS exporter. Upgrading from the Noise release requires pairing again. Programs launched by an agent, external browsers and the operating system use their own network stacks. The manual macOS updater relies on Apple Developer ID and notarization. See the [gateway installation guide](crates/mobius-gateway/README.md) for trust anchors and listener setup.

On an established connection, a 26-byte prompt used 309 bytes of TLS records with either the hardened hybrid baseline or the pure gateway. Across 80 streamed chat turns per build on a simulated 60 ms RTT, 10 Mb/s link, median delivery of the first visible text was 68.64 ms with hybrid and 69.21 ms with the final pure build. Fresh inner handshakes used 2,907 bytes with hybrid and 8,018 bytes with pure. The benchmark used a local deterministic model on an Apple M4 Max.

Tightening third-party authentication was measured separately against that pure gateway. In the same 80-turn chat workload, median time to first visible text was 67.73 ms before and 67.79 ms after. The 26-byte prompt used 309 encrypted bytes and the inner handshake used 8,018 bytes in both builds.

### Provider compatibility

On **2026-12-03**, OpenSSL 4.1.0 offered TLS 1.3 and AES-256-GCM to each public host below, first with standalone ML-KEM-768, then with X25519MLKEM768, requiring ML-DSA-65 in both probes. The production Rust connector also attempted a handshake to each host. No credentials or HTTP requests were sent. These observations describe the edges reached from one network.

| Provider or service | Tested host | Standalone + ML-DSA-65 | Hybrid + ML-DSA-65 | Direct Rust connection |
| --- | --- | --- | --- | --- |
| OpenAI HTTP and socket | `api.openai.com` | Rejected | Rejected | Blocked |
| OpenAI Codex login | `auth.openai.com` | Rejected | Rejected | Blocked |
| OpenAI Codex API | `chatgpt.com` | Rejected | Rejected | Blocked |
| Anthropic | `api.anthropic.com` | Rejected | Rejected | Blocked |
| Mistral | `api.mistral.ai` | Rejected | Rejected | Blocked |
| Kimi | `api.moonshot.ai` | Rejected | Rejected | Blocked |
| DeepSeek | `api.deepseek.com` | Timed out | Unapproved signature | Blocked |
| OpenRouter | `openrouter.ai` | Rejected | Rejected | Blocked |
| A2Agent | `api.a2agent.me` | Rejected | Rejected | Blocked |
| AI/ML API | `api.aimlapi.com` | TLS version alert | TLS version alert | Blocked |
| GitHub Git HTTPS | `github.com` | Rejected | Rejected | Blocked |
| Local qualification server with trusted ML-DSA-65 CA | Loopback TLS fixture | Passed | Passed | Allowed |
| Custom provider or Git origin | Operator-configured host | Depends on origin | Depends on origin | Verified at connection |

Provision private trust anchors through `SSL_CERT_FILE`. To repeat the public probes, run the following with an OpenSSL build that supports both groups. The production connector additionally restricts every issuer signature to ML-DSA-65.

```sh
host=api.openai.com
for group in MLKEM768 X25519MLKEM768; do
  openssl s_client -brief -connect "$host:443" -servername "$host" -verify_hostname "$host" \
    -verify_return_error -tls1_3 -ciphersuites TLS_AES_256_GCM_SHA384 -groups "$group" -sigalgs mldsa65 </dev/null
done
```

## Benchmark

<p align="center"><img src="assets/benchmark-peak-ram.gif" width="600" alt="Grain bar chart of peak sampled RAM: Codex median 1.95 GiB and largest 7.22 GiB; möbius median 0.26 GiB and largest 1.07 GiB."></p>

On 20 Terminal-Bench 4.0 tasks with GPT-6 Luna, möbius 0.17.11 and Codex CLI 0.169.0 each passed 3. möbius used
48.9% fewer tokens and had a lower peak RAM sample on all 20 tasks, and took 17.9% more agent time in total.
Read the [full write-up](https://thinkingsand.dev/research/mobius-harness-token-efficiency/).

## Quick start

Install with [Homebrew](https://github.com/citizenhicks/homebrew-mobius) on macOS or Linux:

```sh
brew tap citizenhicks/mobius
brew trust citizenhicks/mobius
brew install mobius-cli
brew install --cask mobius-app   # the macOS app, optional
```

Then open a project:

```sh
cd /path/to/your/project
mobius
```

The first launch starts a local gateway in the background and opens provider setup.
Connect a provider, choose a model, and start a conversation with the default `@mobius`
Bot. Use `/login` to change providers and `/bot` to edit the Bot.

Built-in providers are **OpenAI, Codex, Anthropic, DeepSeek, Kimi, Mistral,
OpenRouter, AI/ML API, and A2Agent**, plus any endpoint that implements the OpenAI Responses API.

Other ways to install (the [CLI guide](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-cli/README.md) has the details):

- **Prebuilt archive:** download `mobius-<version>-<target>.tar.gz` from
  [Releases](https://github.com/citizenhicks/mobius/releases) for Apple Silicon macOS
  (`aarch64-apple-darwin`) or 64-bit Intel/AMD Linux (`x86_64-unknown-linux-gnu`).
- **Cargo:** `cargo install --locked mobius-cli`. This needs Rust 1.100.0 or newer, and
  `cloudflared` installed separately if you want Quick Connect.

On Linux, sandboxed command execution requires **Bubblewrap**.

### Connect your other devices

```sh
mobius-gateway connect
```

The gateway prints an address and a single-use pairing code. Enter them in the Apple app
under **Use your own gateway**, or run the `mobius pair` command it prints on another
terminal. By default this uses an account-free Cloudflare tunnel whose address changes
when the gateway restarts. The [gateway guide](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-gateway/README.md)
covers stable addresses and direct TLS. Keep the gateway machine awake and reachable for
remote access and scheduled work.

The iPhone and iPad app is in TestFlight beta. If you would rather not host a gateway,
[möbius Cloud](https://mobius.thinkingsand.dev/) runs this same gateway for you; it is in
beta and optional.

## How it fits together

<p align="center"><img src="assets/gateway.svg" width="640" alt="A message from the terminal reaches a bot on your gateway, goes to a model provider and back, runs a tool in the workspace, and the result streams to the Mac, terminal and iPhone at once."></p>

The gateway is where files, commands, provider credentials, and agent sessions live.
Clients send requests and render the same event stream, so work continues while the
gateway runs, even after you close a client.

| Concept | What it means |
| --- | --- |
| **Gateway** | The runtime on your Mac, Linux machine, or cloud host. It serves all your paired clients. |
| **Bot** | A reusable agent profile: purpose, model, tools, instructions, and approval policy. |
| **Chat** | A conversation with one Bot, a selected workspace, and its own durable transcript. |
| **Routine** | A scheduled task owned by a Bot. Each run gets a fresh conversation. |
| **Subagent** | A bounded helper a Bot starts inside a chat for parallel work. |

Each Bot chooses its capabilities. File and shell tools are always present. Memory,
context compaction, subagents, voice, questions, attachments, and artifacts start on;
task lists, workspace instructions, image generation, computer control (Chromium, and
native apps on macOS), and installed Agent Skills or OpenAI-format plugins start off.
MCP and app connectors are not yet supported.

Commands run in a sandbox, **Seatbelt on macOS** and **Bubblewrap on Linux**, and fail
closed if it is unavailable. A Bot's approval policy decides which actions need your
confirmation; **Full access** lets its tools use everything the gateway account can.
The [gateway guide](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-gateway/README.md)
explains these boundaries, computer control, and the Linux desktop.

## Embed the framework

```toml
[dependencies]
mobius = "0.17"
```

You compose an `AgentConfig` from a model router, a sandbox, a checkpoint store, and an
ordered middleware stack. The core owns one linear session and its model and tool loop.
Your application supplies the dependencies and consumes frontend-neutral events.

- **Bring a model:** implement `Model`, or register a built-in provider with `ModelRouter`.
- **Add a capability:** implement `Middleware`. It owns its tools, lifecycle hooks, state,
  commands, and presentation.
- **Build a frontend:** submit `protocol::Op` values and render `protocol::Event` values.
- **Choose storage and execution:** inject a `CheckpointStore` and a `SandboxBackend`.
- **Handle files and images:** inject one `backend::session_files::SessionFileStore` into
  `ModelRouter` and the media-capable middleware. Tool results carry ordered `ContentPart`
  text, image, and file parts; checkpoints store references, not bytes.

Start from the [compile-checked composition example](https://docs.rs/mobius/latest/mobius/#embedded-composition)
in the [API documentation](https://docs.rs/mobius/latest/mobius/). The gateway is the
shipped composition root and the largest worked example.

## Work on this repository

```sh
cargo run --locked -p mobius-cli --bin mobius   # build and run the terminal client
just test                                       # every test in the workspace
just complexity                                 # Clippy, warnings denied
just rules                                      # project rules Clippy cannot express
```

Rust 1.100.0 is pinned in `rust-toolchain.toml`. The shared Cargo configuration uses
`RUSTC_BOOTSTRAP` for the experimental eight-worker compiler frontend; Cargo also
builds independent crates in parallel. Linux sandbox tests need Bubblewrap.

| Path | Owns |
| --- | --- |
| `crates/mobius/src/agent/` | The session and the model and tool loop |
| `crates/mobius/src/backend/` | Model providers, the sandbox, checkpoint storage, and session files |
| `crates/mobius/src/middleware/` | Optional capabilities, one module each |
| `crates/mobius/src/protocol/` | Frontend-neutral operations, events, and presentation records |
| `crates/mobius-gateway/` | Composition, authentication, Bots, sessions, routines, and the wire protocol |
| `crates/mobius-cli/` | The terminal client and its rendering |
| `crates/mobius-client/` | Shared gateway client used by the desktop app |
| `apps/macos/` | The macOS app (workspace member, built on macOS); see [its README](apps/macos/README.md) |
| `crates/mobius/tests/` | Framework integration tests |

Read [AGENTS.md](https://github.com/citizenhicks/mobius/blob/main/AGENTS.md) before you
change anything: it holds the design rules, the Rust style rules, the checks to run
before handoff, and the release order. [Issue reports](https://github.com/citizenhicks/mobius/issues)
and contributions are welcome.

## Documentation

| Read | For |
| --- | --- |
| [User guide](https://mobius.thinkingsand.dev/how) | Setup, everyday workflows, Bots, and settings |
| [Terminal manual](https://mobius.thinkingsand.dev/manual) | Command reference and manual pages |
| [CLI guide](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-cli/README.md) | Installation, provider setup, and terminal controls |
| [Gateway guide](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-gateway/README.md) | Hosting, pairing, sandbox policy, and computer control |
| [Gateway configuration](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-gateway/CONFIGURATION.md) | Every `gateway.toml` setting and environment variable |
| [Bots and context](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-gateway/BOTS.md) | Chats, routines, subagents, and memory boundaries |
| [Rust API](https://docs.rs/mobius/latest/mobius/) | The `mobius` crate |
| [Privacy](https://github.com/citizenhicks/mobius/blob/main/PRIVACY.md) | What leaves your machine |

The four packages share one version number. The three crates are published to
crates.io one at a time and the macOS app is released as a signed build; see
[Releases in AGENTS.md](https://github.com/citizenhicks/mobius/blob/main/AGENTS.md#releases).

## License

[Apache-2.0](LICENSE). See [NOTICE](NOTICE) for third-party attributions.
