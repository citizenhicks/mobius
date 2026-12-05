#!/bin/bash
# Exercise branch resolution without switching the runner's checkout.
set -euo pipefail
scripts="$(cd "$(dirname "$0")" && pwd)"
source_icons="$1"
temp="$(mktemp -d)"
trap 'rm -rf "$temp"' EXIT
git init --quiet "$temp/refs"
export GIT_DIR="$temp/refs/.git"
unset GITHUB_REF GITHUB_BASE_REF
for branch in dev nightly main; do
    git symbolic-ref HEAD "refs/heads/$branch"
    "$scripts/channel-art.sh" "$source_icons" "$temp/assets"
    if [[ "$branch" == main ]]; then
        for icon in "$source_icons"/AppIcon*.icon; do
            diff -qr "$icon" "$temp/assets/${icon##*/}"
        done
        plutil -convert json -o - "$temp/assets/ChannelAppearance.plist" | grep -Fxq '{}'
    else
        case "$branch" in
            dev) label=DEV; rgb=14462290 ;;
            nightly) label=NIGHTLY; rgb=10056412 ;;
            *) exit 1 ;;
        esac
        plist="$temp/assets/ChannelAppearance.plist"
        test "$(plutil -extract label raw "$plist")" = "$label"
        test "$(plutil -extract rgb raw "$plist")" = "$rgb"
        for icon in "$source_icons"/AppIcon*.icon; do
            asset="$temp/assets/${icon##*/}"
            test -s "$asset/Assets/ReleaseMark.png"
            jq -e '[.groups[].layers[] | select(."image-name" == "ReleaseMark.png")] | length == 1' "$asset/icon.json" >/dev/null
        done
    fi
done
git symbolic-ref HEAD refs/heads/feature
if ACTION=install "$scripts/channel-art.sh" "$source_icons" "$temp/assets"; then
    echo 'Unexpectedly accepted an archive with no release branch' >&2
    exit 1
fi
git symbolic-ref HEAD refs/heads/nightly
if GITHUB_REF=refs/tags/mobius-desktop-v0.18.0 "$scripts/channel-art.sh" "$source_icons" "$temp/assets"; then
    echo 'Unexpectedly accepted a stable tag on Nightly' >&2
    exit 1
fi
