# möbius for macOS

The native macOS client for a möbius gateway, written in Rust with
[GPUI](https://www.gpui.rs). Chats open in the main page; files, changes, terminals and
browser tabs sit beside the conversation. The gateway owns sessions, tools, model
catalogs, approvals and transcript presentation; this app renders them and adds the
native pieces: dictation, voice, computer control and an embedded Chromium.

![möbius for macOS](../../assets/screenshots/macos-dark.png)

Install the signed build with Homebrew, or download it from
[Releases](https://github.com/citizenhicks/mobius/releases) (`mobius-desktop-v*`):

```sh
brew tap citizenhicks/mobius
brew install --cask mobius-app
```

Settings → Version opens the promoted, notarized disk image for manual installation. It runs the local gateway by default and can pair with
any other gateway with a one-time code, or sign in to möbius Cloud.

Cloud endpoints and sign-in providers come from `platform/Info.plist`'s `MobiusCloud`
dictionary, overlaid by `~/.mobius/cloud.json`. The app writes the bundled defaults
there only when the file is missing; edit it and restart to use your own service.
[cloud.example.json](cloud.example.json) shows a complete configuration. Your service
must implement the same desktop PKCE sign-in, account and gateway API contract; listing
a provider does not add it to the server. Gateways use TLS WebSockets and the `{id}`
placeholder is the first 24 lowercase hex digits of SHA-256 of the lowercase account UUID.
One to four unique providers are supported. `ageGate: null` skips Apple's age sheet.
A build without either configuration has no Cloud sign-in. Changing the API URL
requires a new sign-in; 0.17.7 also requires existing Cloud users to sign in once again
because credentials are now isolated by the complete service URL.

Cloud account HTTPS and gateway WSS require TLS 1.3, AES-256-GCM and either
standalone ML-KEM-768 or X25519MLKEM768. Both exchanges accept a hostname-verified
ML-DSA-65, RSA or ECDSA certificate. The bundled Cloud API at
`https://mobius-prod.thinkingsand.dev:443` and its matched hosted relay trust public
CAs only. Custom origins also accept private roots from `SSL_CERT_FILE`.
Account HTTP refuses redirects. The paired channel inside WSS requires standalone
ML-KEM-768 and the pinned ML-DSA-65 identity. Browser
sign-in runs in the system authentication session.

## Build and run

Requires Apple Silicon, macOS 27.3+, Xcode 27.3+, Rust 1.100.0, CMake and
Ninja (`brew install cmake ninja`). The app is a member of the root Cargo workspace and shares
`Cargo.lock`, `target/`, and `crates/*` with the framework, gateway, and CLI. Swift Package Manager
fetches the pinned, namespaced LiveKitWebRTC framework for native voice, and the first
build downloads the pinned Chromium (CEF) into `target/cef`.

The workspace inherits the Rust pin and the experimental eight-worker compiler
frontend from the repository root, using the shared `.cargo/config.toml` and
`RUSTC_BOOTSTRAP`.

```sh
cargo run --locked -p mobius-desktop
MOBIUS_BUILD_PROFILE=dev apps/macos/scripts/bundle.sh
open "target/bundle/möbius Nightly.app"  # RC versions
```

`scripts/bundle.sh` builds a release bundle. Set `MOBIUS_SIGNING_IDENTITY` to a
Developer ID identity for distribution; development bundles are signed ad hoc. The
bundle carries the gateway, the native bridge, WebRTC, Chromium with its helper apps,
and icons, and runs without a source checkout. The build links to a signed bundle under
`~/Library/Caches`, outside Documents, so FileProvider cannot add metadata that breaks
the signature.

The nightly RC installs as **möbius Nightly.app**. It uses `~/.mobius-nightly` for its gateway and pairing tokens, port 8742 for the local listener, and a separate Chromium profile. Stable uses port 8741.

Packaged builds follow the same channels as iOS. The app icon and window edge use gold DEV on `dev` and violet NIGHTLY on `nightly`. A bundle from `main` uses the original icon. The packager generates both treatments from the same Icon Composer source.

## Browser and native control

Browser tabs are Chromium through CEF: native views over the pane with the app's own
toolbar, one persistent profile and downloads to `~/Downloads`. Only the bundled app has
Chromium; `cargo run` starts without it. When the gateway runs on this Mac, a chat's
agent drives that chat's own tab instead of a headless browser, if its sandbox allows
network access, through a Unix socket under `~/Library/Caches/app.mobius.desktop` that
only that page answers. Chromium never opens a debugging port. Native voice uses a
namespaced WebRTC SDK so it can coexist with Chromium; every bundle is checked for
duplicate Objective-C classes.

Dictation, voice and computer control need the matching macOS permissions, and
computer control stays off until enabled in Settings. In System Settings → Privacy & Security →
System & App Protection Override, click +, select möbius and choose the apps to control.
macOS access and the Bot’s Allow Once or Always Allow choice are independent.
App actions return app-scoped
screenshots; full-display capture is an explicit `desktop.screenshot(displayId)`.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy -p mobius-desktop -p mobius-browser-helper -p mobius-client --all-targets --all-features --locked -- -D warnings
cargo test -p mobius-desktop -p mobius-browser-helper -p mobius-client --all-targets --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc -p mobius-desktop -p mobius-browser-helper -p mobius-client --all-features --locked --no-deps
sh apps/macos/scripts/rules.sh
python3 apps/macos/scripts/check-native.py
```

`MOBIUS_SNAPSHOT=<dir> cargo run -p mobius-desktop --features snapshot` renders the app's visual
scenarios to PNGs; `MOBIUS_SNAPSHOT_ONLY=readme-hero` renders the picture above from
fixture data only. Read the repository's [AGENTS.md](../../AGENTS.md) and this app's
[AGENTS.md](AGENTS.md) before changing anything.

## License

[Apache-2.0](LICENSE). Third-party fonts, icons, the noVNC viewer and the public-domain
background prints are listed in [assets/NOTICE](assets/NOTICE).
