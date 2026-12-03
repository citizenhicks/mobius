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

**Project policy effective July 1, 2027.** Wherever Möbius controls TLS, it will accept only NIST-standardized post-quantum algorithms for public-key authentication and key establishment. A connection must meet both requirements to proceed. The documented platform exceptions continue to apply where the platform controls the protocol or TLS negotiation.

The paired gateway channel already uses ML-DSA-65 to authenticate the gateway, standalone ML-KEM-768 to establish session keys, and AES-256-GCM to encrypt application data. [NIST signature standard (FIPS 204)](https://csrc.nist.gov/pubs/fips/204/final) · [NIST key-establishment standard (FIPS 203)](https://csrc.nist.gov/pubs/fips/203/final)

### Current connection policy

| Connection | Key exchange and peer authentication |
| --- | --- |
| Möbius client ↔ gateway, through a relay | TLS 1.3, standalone ML-KEM-768, and a paired ML-DSA-65 public key. The relay forwards encrypted records. Pairing, login, chat, remote desktop and gateway-carried audio share this channel. |
| Möbius client ↔ direct TLS gateway | The same pure profile with a hostname-verified ML-DSA-65 certificate chain and an independently installed CA. |
| Gateway ↔ model API, OAuth endpoint or provider WebSocket | The configured provider client offers standalone and hybrid ML-KEM and can negotiate conventional TLS 1.3 or TLS 1.2. It verifies the destination certificate and hostname. This applies to the provider operation, including custom provider base URLs. |
| Incoming third-party HTTPS webhooks | One ML-DSA-65 identity serves the port. The listener chooses pure when offered. Hybrid is available only to HTTP/1.1 webhook senders. |
| Generic external HTTPS, runtime downloads and extension Git | TLS 1.3 and AES-256-GCM. Either standalone ML-KEM-768 or X25519MLKEM768 is required. Both accept a verified ML-DSA-65, RSA or ECDSA identity. Git operations at exactly `github.com:443` can negotiate conventional TLS and trust public CAs only. |
| Managed npm install | Only the Playwright tarballs pinned in the gateway lockfile may use conventional HTTPS at `registry.npmjs.org:443`. The gateway verifies the hostname and public CA chain, refuses redirects, and npm checks each SHA-512 integrity hash. Custom registries require the ordinary external TLS profile. |
| Rust WSS relays and macOS Cloud account HTTPS | Require the ordinary external TLS 1.3 profile. Quick Tunnel relays on port 443, the bundled macOS Cloud API and its matched hosted relay trust public CAs only. Custom origins can also use operator roots. Account HTTPS refuses redirects. |
| iOS outer WSS and Cloud account HTTPS | Apple’s system TLS 1.3 verifies the endpoint. The app refuses redirects and cannot enforce a PQ exchange on this leg. The paired gateway channel inside WSS stays pure. |
| Apple sign-in, APNs and platform control APIs | Apple identity tokens use RS256. Apple client and APNs provider tokens use ES256. Managed hosting and tunnel control APIs use platform HTTPS, whose group and signature can be classical. |
| Direct WebRTC call media | WebRTC negotiates its own DTLS-SRTP session with the media provider. It has no Möbius PQ guarantee. |
| Local operator TCP and stored data | Local TCP uses an operator credential on loopback. Transport encryption ends at each application endpoint. Disk, backup and operating-system protections have separate owners. |

Pure gateway TLS uses AES-256-GCM with SHA-384. On generic external connections, either form of ML-KEM protects recorded traffic against later key recovery. Standalone ML-KEM with an RSA or ECDSA certificate provides post-quantum key exchange only. A fully post-quantum connection also authenticates the peer with ML-DSA-65. Model operations and GitHub Git can negotiate conventional key agreement and additional cipher suites in Rust. A new remote session on either gateway transport proves knowledge of the pairing credential in both directions using HMAC-SHA-256 over that session's TLS exporter. Upgrading from the Noise release requires pairing again. Programs launched by an agent, external browsers and the operating system use their own network stacks. The manual macOS updater relies on Apple Developer ID and notarization. See the [gateway installation guide](crates/mobius-gateway/README.md) for trust anchors and listener setup.

On an established connection, a 26-byte prompt used 309 bytes of TLS records with either the hardened hybrid baseline or the pure gateway. Across 80 streamed chat turns per build on a simulated 60 ms RTT, 10 Mb/s link, median delivery of the first visible text was 68.64 ms with hybrid and 69.21 ms with the final pure build. Fresh inner handshakes used 2,907 bytes with hybrid and 8,018 bytes with pure. The benchmark used a local deterministic model on an Apple M4 Max.

In a separate release-build comparison of the outbound policy change, the median time to first visible text was 69.62 ms before and 69.18 ms after (p95 71.01 and 71.20 ms). Each build completed 80 chat turns over the simulated link. The prompt used 309 encrypted bytes and the inner handshake used 8,018 bytes in both builds. The local model isolates gateway and tunnel overhead from public model latency.

### Provider compatibility

On **2026-12-03** the production Rust provider client reached every built-in provider’s public host from one network. The table records the actual negotiated connection and the unauthenticated HTTP response. The client offered ML-KEM-768 and X25519MLKEM768 before conventional groups. Separate OpenSSL 4.1.0 probes forced TLS 1.3, AES-256-GCM and standalone ML-KEM-768, once with RSA/ECDSA authentication and once with ML-DSA-65. No tested provider completed either standalone probe. DeepSeek timed out on both. No prompts, credentials or paid requests were sent.

| Provider | Tested host | Production TLS and key exchange | Application check |
| --- | --- | --- | --- |
| OpenAI API and Live | `api.openai.com` | 1.3, hybrid, AES-256-GCM | Models returned 401 |
| Codex login and API | `auth.openai.com`, `chatgpt.com` | 1.3, hybrid, AES-256-GCM on both | Login host answered HEAD with 200 and 302 on separate checks. Codex API base answered HEAD with 404. |
| Anthropic | `api.anthropic.com` | 1.3, hybrid, AES-256-GCM | Models returned 401 |
| Mistral | `api.mistral.ai` | 1.3, hybrid, AES-256-GCM | Models returned 401 |
| Kimi | `api.moonshot.ai` | 1.3, hybrid, AES-256-GCM | Models returned 401 |
| DeepSeek | `api.deepseek.com` | 1.3, hybrid, AES-128-GCM | Models returned 401 |
| OpenRouter | `openrouter.ai` | 1.3, hybrid, AES-256-GCM | Public models returned 200 |
| A2Agent | `api.a2agent.me` | 1.3, X25519, AES-256-GCM | Public models returned 200 |
| AI/ML API | `api.aimlapi.com` | 1.2, X25519, AES-128-GCM | Public models returned 200 |

Here **hybrid** means X25519MLKEM768. The separate WebPKI probes verified RSA-PSS authentication at Kimi and DeepSeek and ECDSA at the other model hosts. A2Agent and AI/ML API required the provider exception.

| Runtime or Git source | Tested host | Result with the Rust transport for that operation |
| --- | --- | --- |
| Node.js | `nodejs.org` | ECDSA. HEAD for the pinned 26.13.1 macOS ARM64 archive returned 200. |
| npm registry | `registry.npmjs.org` | Cold setup fetched both locked Playwright 1.65.0 tarballs from the default registry and launched Chromium. A separate probe verified TLS 1.2 with X25519 and ECDSA. |
| Playwright Chromium | `cdn.playwright.dev` → `storage.googleapis.com` | RSA-PSS at the redirect and ECDSA at Google Storage. HEAD for Chrome 158.0.8127.18 returned 200 on Linux x64 and macOS ARM64. |
| GitLab, Codeberg and SourceHut | `gitlab.com`, `codeberg.org`, `git.sr.ht` | Each returned a public Git upload-pack advertisement. The Rust client also verified both hops through the GitLab 308 and Codeberg 301 redirects. |
| GitHub | `github.com` | Git transport negotiated TLS 1.3, X25519 and AES-128-GCM and received a public Git upload-pack advertisement (200). |
| Bitbucket | `bitbucket.org` | The required generic Git TLS profile failed before HTTP. |

Checks at the Cloudflare API, Quick Tunnel control and hosted Cloud origin negotiated TLS 1.3, hybrid and AES-256-GCM. The Blaxel API negotiated TLS 1.3, hybrid and AES-128-GCM. Workers fetch and the external cloudflared process control their own TLS negotiation. The native Rust relay and account clients enforce the ordinary profile.

Custom endpoints must complete the TLS checks for their operation on their own host. Custom provider and ordinary external endpoints can add private trust anchors through `SSL_CERT_FILE`. These results cover the network leg tested. Account authorization, model access, quotas and media negotiation require their own checks.

To check each generic external key exchange independently, use a compatible OpenSSL build. Set `sigs=mldsa65` to require post-quantum authentication as well.

```sh
host=api.openai.com
sigs=mldsa65:ECDSA+SHA256:ECDSA+SHA384:RSA-PSS+SHA256:RSA-PSS+SHA384:RSA-PSS+SHA512:RSA+SHA256:RSA+SHA384:RSA+SHA512
for group in MLKEM768 X25519MLKEM768; do
  openssl s_client -brief -connect "$host:443" -servername "$host" -verify_hostname "$host" \
    -verify_return_error -tls1_3 -ciphersuites TLS_AES_256_GCM_SHA384 -groups "$group" -sigalgs "$sigs" </dev/null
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
