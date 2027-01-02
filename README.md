![möbius Dev preview](assets/channels/dev.png)

<h1 align="center">möbius</h1>

<p align="center"><strong>An open-source runtime for embedded agents.</strong></p>
<p align="center">A Rust framework, a self-hosted gateway, a terminal client, and a native macOS app.</p>

<p align="center">
  <a href="https://crates.io/crates/mobius"><img src="https://img.shields.io/crates/v/mobius?label=mobius" alt="Stable mobius crate on crates.io"></a>
  <a href="https://github.com/citizenhicks/mobius/releases?q=prerelease%3Atrue+%22nightly+framework%22"><img src="https://img.shields.io/badge/nightly-RCs-blueviolet" alt="Nightly release candidates"></a>
  <a href="https://github.com/citizenhicks/mobius/actions/workflows/ci.yml?query=branch%3Amain+event%3Aworkflow_dispatch"><img src="https://img.shields.io/github/actions/workflow/status/citizenhicks/mobius/ci.yml?branch=main&amp;event=workflow_dispatch&amp;label=CI" alt="Rust CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue" alt="Apache 2.0 license"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#how-it-fits-together">How it fits together</a> ·
  <a href="#benchmark">Benchmark</a> ·
  <a href="#embed-in-rust">Embed</a> ·
  <a href="#documentation">Docs</a>
</p>

## Quick start

Install with [Homebrew](https://github.com/citizenhicks/homebrew-mobius) on macOS or Linux:

```sh
brew tap citizenhicks/mobius
brew trust citizenhicks/mobius
brew install mobius-cli
brew install --cask mobius-app   # optional native macOS app
```

Open a project and run `mobius`:

```sh
cd /path/to/your/project
mobius
```

First launch starts a local gateway in the background, walks you through connecting a provider (OpenAI, Codex, Anthropic, DeepSeek, Kimi, Mistral, OpenRouter, AI/ML API, LiteLLM, A2Agent, Tinker, TrustedRouter, MartLLM, Atlas Cloud, AI API (aiapi.network), Infer, or any OpenAI Responses API endpoint), and opens a chat with the default `@mobius` Bot. Use `/login` to switch providers and `/bot` to edit the Bot.

<details>
<summary>Other install options &amp; remote pairing</summary>

- **Prebuilt archives:** download `mobius-<version>-<target>.tar.gz` from [Releases](https://github.com/citizenhicks/mobius/releases) for Apple Silicon macOS (`aarch64-apple-darwin`) or x86_64 Linux (`x86_64-unknown-linux-gnu`).
- **Cargo:** `cargo install --locked mobius-cli` (requires Rust 1.100.0+; install `cloudflared` separately for Quick Connect).
- **Linux sandbox:** sandboxed command execution requires **Bubblewrap**.
- **Pair another device:** run `mobius-gateway connect` on the gateway host, then run the printed `mobius pair` command on the other machine. Quick Connect uses an account-free Cloudflare tunnel; see the [gateway guide](crates/mobius-gateway/README.md) for custom domains and direct TLS.

</details>

## How it fits together

<p align="center">
  <img src="assets/gateway.svg" width="800" alt="Clients (macOS app and terminal CLI) stream live events to a self-hosted gateway on Mac or Linux, which runs the mobius agent runtime, executes sandboxed workspace tools, and calls cloud or OpenAI-compatible model providers.">
</p>

The **gateway** runs on your Mac or Linux machine and owns workspaces, sandboxed tools, provider keys, and agent sessions. Clients stream the same live transcript, so tasks keep running even after you close a window.

- **Bots** — reusable agent profiles with their own model, instructions, capabilities, and approval policy.
- **Chats & routines** — durable per-workspace transcripts, bounded subagents, and scheduled runs.
- **Sandboxed by default** — shell commands run in **Seatbelt** (macOS) or **Bubblewrap** (Linux) and fail closed if unavailable.

See the [gateway guide](crates/mobius-gateway/README.md) for hosting, pairing, capabilities, and computer control.

## Benchmark

<p align="center"><img src="assets/benchmark-peak-ram.gif" width="600" alt="Grain bar chart of peak sampled RAM: Codex median 1.95 GiB and largest 7.22 GiB; möbius median 0.26 GiB and largest 1.07 GiB."></p>

On 20 Terminal-Bench 4.0 tasks with GPT-6 Luna, möbius 0.17.11 and Codex CLI 0.169.0 each passed 3. möbius used **48.9% fewer tokens** and **lower peak RAM on all 20 tasks** (0.26 GiB vs 1.95 GiB median), taking 17.9% more total agent time. Read the [full write-up](https://thinkingsand.dev/research/mobius-harness-token-efficiency/).

## Embed in Rust

Build your own agent or frontend directly on the core [`mobius`](https://crates.io/crates/mobius) crate:

```sh
cargo add mobius
```

Compose an `AgentConfig` from a `ModelRouter`, `SandboxBackend`, `CheckpointStore`, and ordered `Middleware` stack, then drive the session through frontend-neutral `protocol::Op` and `protocol::Event` streams. Start from the [embedded composition example](https://docs.rs/mobius/latest/mobius/#embedded-composition) on docs.rs, or inspect [`crates/mobius-gateway/`](crates/mobius-gateway/) as the full reference host.

## Workspace & contributing

| Package | Path | Role |
| --- | --- | --- |
| [`mobius`](https://crates.io/crates/mobius) | `crates/mobius/` | Core agent loop, model providers, sandbox, checkpoints, and middleware |
| [`mobius-gateway`](https://crates.io/crates/mobius-gateway) | `crates/mobius-gateway/` | Headless server for pairing, Bots, chats, and routines |
| [`mobius-cli`](https://crates.io/crates/mobius-cli) | `crates/mobius-cli/` | Terminal client (bundles `mobius-gateway`) |
| `mobius-desktop` | [`apps/macos/`](apps/macos/) | Native macOS app (Rust and GPUI; signed releases, not on crates.io) |

Develop on `dev` (Rust 1.100.0 is pinned in `rust-toolchain.toml`; Linux sandbox tests need Bubblewrap):

```sh
cargo run --locked -p mobius-cli --bin mobius   # run the CLI from source
just test                                       # run workspace tests
just complexity && just rules                   # Clippy + project rules
```

Read [CONTRIBUTING.md](CONTRIBUTING.md) for adding providers and running checks, and [AGENTS.md](AGENTS.md) for architecture boundaries and release contracts. Promotions between `dev`, `nightly`, and `main` run through [Prepare contribution](.github/workflows/prepare-contribution.yml) and the [branch policy](.github/check-lane.py). [Issues](https://github.com/citizenhicks/mobius/issues) and PRs are welcome.

## Documentation

- [CLI guide](crates/mobius-cli/README.md) — installation, provider setup, and terminal controls
- [Gateway guide](crates/mobius-gateway/README.md) — hosting, pairing, sandboxing, and computer control
- [Gateway configuration](crates/mobius-gateway/CONFIGURATION.md) — `gateway.toml` settings and environment variables
- [Bots and context](crates/mobius-gateway/BOTS.md) — chats, routines, subagents, and memory boundaries
- [Transport encryption](crates/mobius-gateway/ENCRYPTION.md) & [Gateway contracts](crates/mobius-gateway/CONTRACTS.md) — PQ TLS, wire and storage revisions
- [macOS app](apps/macos/README.md) · [Rust API](https://docs.rs/mobius/latest/mobius/) · [Privacy](PRIVACY.md)

## License

[Apache-2.0](LICENSE) · See [NOTICE](NOTICE) for third-party attributions.
