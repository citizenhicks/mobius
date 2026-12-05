#!/usr/bin/env bash
# Install the tunnel helper beside a gateway executable and ship its license.
set -euo pipefail
bin_dir=${1:?expected binary output directory}
license_dir=${2:-$bin_dir}
version=2026.12.0
license_sha=58d1e17ffe5109a7ae296caafcadfdbe6a7d176f0bc4ab01e12a689b0499d8bd
os=$(uname -s)
case "$os-$(uname -m)" in
    Darwin-arm64)
        asset=cloudflared-darwin-arm64.tgz
        sha=898c3fbb9660b56c1badc03e9cb978e9c503c206dc9ce611126da681de726d60 ;;
    Darwin-x86_64)
        asset=cloudflared-darwin-amd64.tgz
        sha=09d1bf18ac1659e14d008e4111be2e312b0227173ace39f96219c8e1fa3bf5a7 ;;
    Linux-x86_64)
        asset=cloudflared-linux-amd64
        sha=55a73f40dfac9bee4a3bde83d8e8ff9364ba35816c4921adca949dc4fb9ba3ef ;;
    Linux-aarch64)
        asset=cloudflared-linux-arm64
        sha=113022beb797eb4bb1fa4a32f451aac7ea013dbfad1a55ee22b59c424bf2d373 ;;
    *) echo "Unsupported cloudflared host: $os $(uname -m)" >&2; exit 1 ;;
esac

sha256_check() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum -c -
    else
        shasum -a 256 -c -
    fi
}

cache_root=${XDG_CACHE_HOME:-$HOME/.cache}
if [[ $os == Darwin && -z ${XDG_CACHE_HOME:-} ]]; then cache_root="$HOME/Library/Caches"; fi
cache="$cache_root/mobius/cloudflared/$version"
mkdir -p "$cache" "$bin_dir" "$license_dir"
work=$(mktemp -d "$cache/.build.XXXXXX")
trap 'rm -rf "$work"' EXIT

fetch() {
    local name=$1 expected=$2 url=$3
    if [[ -f "$cache/$name" ]] && printf '%s  %s\n' "$expected" "$cache/$name" | sha256_check >/dev/null; then
        return
    fi
    curl --fail --location --silent --show-error \
        --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 180 --retry 2 \
        --output "$work/$name" "$url"
    printf '%s  %s\n' "$expected" "$work/$name" | sha256_check
    mv -f "$work/$name" "$cache/$name"
}

fetch "$asset" "$sha" "https://github.com/cloudflare/cloudflared/releases/download/$version/$asset"
fetch LICENSE "$license_sha" "https://raw.githubusercontent.com/cloudflare/cloudflared/$version/LICENSE"
if [[ $asset == *.tgz ]]; then
    tar -xOzf "$cache/$asset" cloudflared > "$work/cloudflared"
    install -m 755 "$work/cloudflared" "$bin_dir/cloudflared"
else
    install -m 755 "$cache/$asset" "$bin_dir/cloudflared"
fi
install -m 644 "$cache/LICENSE" "$license_dir/cloudflared-LICENSE"
"$bin_dir/cloudflared" --version
