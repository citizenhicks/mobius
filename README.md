![möbius Nightly preview](assets/channels/nightly.png)

<h1 align="center">möbius</h1>

<p align="center"><strong>An open-source runtime for coding agents.</strong></p>
<p align="center">A Rust framework, a gateway that runs your agents, a terminal client, and a native macOS app.<br>Run it on your own machine and pick up the same conversation from your Mac or terminal.</p>

<p align="center">
  <a href="https://github.com/citizenhicks/mobius/blob/dev/crates/mobius/Cargo.toml"><img src="https://img.shields.io/badge/dev-mobius%20source-gold" alt="Dev · mobius framework source"></a>
  <a href="https://github.com/citizenhicks/mobius/actions/workflows/contribution.yml?query=branch%3Anightly+event%3Apush"><img src="https://img.shields.io/github/actions/workflow/status/citizenhicks/mobius/contribution.yml?branch=nightly&amp;event=push&amp;label=nightly%20checks" alt="Nightly branch checks"></a>
  <a href="https://github.com/citizenhicks/mobius/releases?q=prerelease%3Atrue+%22nightly+framework%22"><img src="https://img.shields.io/badge/nightly-mobius%20RCs-blueviolet" alt="Nightly · mobius framework release candidates"></a>
  <a href="https://github.com/citizenhicks/mobius/actions/workflows/ci.yml?query=branch%3Amain+event%3Aworkflow_dispatch"><img src="https://img.shields.io/github/actions/workflow/status/citizenhicks/mobius/ci.yml?branch=main&amp;event=workflow_dispatch&amp;label=production%20Rust%20CI" alt="Production Rust CI on main"></a>
  <a href="https://crates.io/crates/mobius"><img src="https://img.shields.io/crates/v/mobius?label=stable%20mobius" alt="Stable mobius framework crate on crates.io"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue" alt="Apache 2.0 license"></a>
</p>

<p align="center">
  <a href="#benchmark">Benchmark</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#embed-the-framework">Embed</a> ·
  <a href="#work-on-this-repository">Contribute</a> ·
  <a href="https://docs.rs/mobius/latest/mobius/">Rust API</a>
</p>

## What is in this repository

| Crate | Path | What it is | Use it when |
| --- | --- | --- | --- |
| [`mobius`](https://crates.io/crates/mobius) | `crates/mobius/` | The agent framework: one session and its model and tool loop, with pluggable models, sandboxes, storage, and capabilities | You are building your own agent or frontend in Rust |
| [`mobius-gateway`](https://crates.io/crates/mobius-gateway) | `crates/mobius-gateway/` | The headless server that runs the agents: pairing, Bots, chats, and scheduled routines | You are hosting agents for one or more clients |
| [`mobius-cli`](https://crates.io/crates/mobius-cli) | `crates/mobius-cli/` | The `mobius` terminal client, packaged with the `mobius-gateway` executable | You want to use möbius in a terminal |
| `mobius-desktop` | [`apps/macos/`](apps/macos/) | The native macOS app (Rust and GPUI), shipped as a signed app, not on crates.io | You want to use möbius on a Mac |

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

The gateway prints an address and a single-use pairing code. Run the printed
`mobius pair` command in another terminal. Quick Connect uses an account-free
Cloudflare tunnel whose address changes when the gateway restarts. The
[gateway guide](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-gateway/README.md)
covers stable addresses and direct TLS. Keep the gateway machine awake and reachable for
remote access and scheduled work.

## How it fits together

```mermaid
flowchart LR
    cli[Terminal client] <--> gateway[Self-hosted gateway]
    mac[macOS app] <--> gateway
    gateway <--> model[Model provider]
    gateway <--> workspace[Workspace files and tools]
```

The gateway is where files, commands, provider credentials, and agent sessions live.
Clients send requests and render the same event stream, so work continues while the
gateway runs, even after you close a client.

| Concept | What it means |
| --- | --- |
| **Gateway** | The runtime on a Mac or Linux host you operate. It serves all your paired clients. |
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

Develop on `dev`. Use [Prepare contribution](.github/workflows/prepare-contribution.yml) for promotions and backmerges. The [branch policy](.github/check-lane.py) checks the route, urgent-fix label and ancestry.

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
| [CLI guide](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-cli/README.md) | Installation, provider setup, and terminal controls |
| [Gateway guide](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-gateway/README.md) | Hosting, pairing, sandbox policy, and computer control |
| [Gateway configuration](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-gateway/CONFIGURATION.md) | Every `gateway.toml` setting and environment variable |
| [Transport encryption](crates/mobius-gateway/ENCRYPTION.md) | Pairing security, TLS policy, tested provider hosts and verification commands |
| [Gateway contracts](crates/mobius-gateway/CONTRACTS.md) | Wire and storage revisions, upgrade boundaries, rollback and reconnect behavior |
| [Bots and context](https://github.com/citizenhicks/mobius/blob/main/crates/mobius-gateway/BOTS.md) | Chats, routines, subagents, and memory boundaries |
| [Rust API](https://docs.rs/mobius/latest/mobius/) | The `mobius` crate |
| [Privacy](https://github.com/citizenhicks/mobius/blob/main/PRIVACY.md) | What leaves your machine |

The [crate release workflow](.github/workflows/release.yml) publishes the crates. The macOS app uses its own [signed release](.github/workflows/desktop-release.yml) and [stable promotion](.github/workflows/desktop-promote.yml) workflows.

## License

[Apache-2.0](LICENSE). See [NOTICE](NOTICE) for third-party attributions.
