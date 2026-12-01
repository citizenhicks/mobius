#!/usr/bin/env bash
# Install the tunnel helper beside a gateway executable and ship its license.
set -euo pipefail
bin_dir=${1:?expected binary output directory}
license_dir=${2:-$bin_dir}
version=2026.11.2
license_sha=58d1e17ffe5109a7ae296caafcadfdbe6a7d176f0bc4ab01e12a689b0499d8bd
os=$(uname -s)
case "$os-$(uname -m)" in
    Darwin-arm64)
        asset=cloudflared-darwin-arm64.tgz
        sha=f6d58eeec91ad1ec5fd1f7e4a587303772929b2625be5d24068033851c36ff55 ;;
    Darwin-x86_64)
        asset=cloudflared-darwin-amd64.tgz
        sha=6153d9ec629174882a3adbff2f7dc5a24b4f3bdd7ccc38eaa84fba26eb890311 ;;
    Linux-x86_64)
        asset=cloudflared-linux-amd64
        sha=56f13335143ec0e22772963290683a84a04114a35ec64cbc794a4d39ff9bb8cf ;;
    Linux-aarch64)
        asset=cloudflared-linux-arm64
        sha=04a7b7f08bce85d56b26ffe1fdbfbb21a074495a363d16f0783c40e25b5c5281 ;;
    *) echo "Unsupported cloudflared host: $os $(uname -m)" >&2; exit 1 ;;
esac

sha256_check() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum --check "$@"
    else
        shasum -a 256 --check "$@"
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
    if [[ -f "$cache/$name" ]] && printf '%s  %s\n' "$expected" "$cache/$name" | sha256_check --status; then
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
