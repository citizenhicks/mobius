# Contributing to möbius

Develop on `dev` (Rust `1.100.0` is pinned in `rust-toolchain.toml`; Linux sandbox tests need Bubblewrap). Read [AGENTS.md](AGENTS.md) for architecture boundaries and release contracts.

## Local checks

Run these before opening a pull request:

```sh
just fmt         # rustfmt
just complexity  # cargo clippy --all-targets --all-features --locked -- -D warnings
just rules       # .github/rules.sh + apps/macos/scripts/rules.sh
just test        # workspace tests
```

All production Rust code must compile without warnings (`-D warnings`) and pass `.github/rules.sh` (no `.clone()` / `.cloned()` / `::clone(` in production code except `Arc::clone`, `Rc::clone`, and `Weak::clone`; no `serde` aliases; native test modules).

## Adding a Chat Completions provider

Standard OpenAI-compatible Chat Completions providers are declarative and auto-discovered at build time from `crates/mobius/src/backend/model/compatible/`. Keep provider PRs minimal: **no core loop changes, no default provider changes, and no edits to `mod.rs`, `provider.rs`, `sandbox.rs`, or shared test files.**

1. **Add the two TOML files** under `crates/mobius/src/backend/model/compatible/`:
   - `<id>_provider.toml` — immutable provider manifest (`language_apis = ["chat_completions"]`, `symbol`, `label`, `description`, `base_url` on HTTPS port 443, `tool_discovery`, `supported_tool_discovery`, `search`, `credential_env`, optional `headers` and `max_output_tokens`).
   - `<id>.toml` — optional default model catalog (`default_model` and `[[models]]`), which operators can override at runtime in `<state dir>/models/<id>.toml`.
   - `crates/mobius/build.rs` discovers every `*_provider.toml` in `compatible/` automatically. Exact HTTPS `:443` host pinning, redirect refusal, keyless-endpoint rejection, sandbox credential hiding, tool-discovery checks, and gateway catalog advertisement tests all run automatically for every provider in `compatible/`.
2. **Add the monochrome provider SVG icon** for macOS (and supply it for iOS):
   - Add a single-color `currentColor` SVG (no background badge) at `apps/macos/assets/icons/provider.<camelCaseId>.svg`.
   - Map `("<id>", "provider.<camelCaseId>")` in `apps/macos/src/ui/primitives/glyphs.rs` and set `symbol = "<id>"` in `<id>_provider.toml`.
   - Add a nominative artwork attribution entry in `apps/macos/assets/NOTICE`.
   - Note: the iOS app lives in a separate repository; include the same `currentColor` SVG in the PR description or macOS asset so it can be added to iOS cleanly.
3. **Update provider documentation:**
   - `README.md` (first-launch provider list)
   - `crates/mobius-cli/README.md` (`<ENV>_API_KEY` list)
   - `crates/mobius-gateway/README.md` (automation provider ID list)
   - `crates/mobius-gateway/CONFIGURATION.md` (overridable catalog and seeded provider lists)

Only add a dedicated `crates/mobius/src/backend/model/<id>.rs` module when a provider genuinely requires custom wire framing, custom error classification, or credentialless endpoints.
