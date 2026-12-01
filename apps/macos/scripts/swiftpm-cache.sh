#!/bin/bash
# Shared by native builds and release signing; keep SwiftPM out of FileProvider.
set -euo pipefail
app_dir="$(cd "$(dirname "$0")/.." && pwd)"
# Key compiled modules by checkout and package inputs so updated binary headers get rebuilt.
package_key="$(shasum -a 256 "$app_dir/platform/Package.swift" "$app_dir/platform/Package.resolved" | shasum -a 256 | cut -c 1-16)"
printf '%s\n' "$HOME/Library/Caches/dev.thinkingsand.mobius/swiftpm/$package_key"
