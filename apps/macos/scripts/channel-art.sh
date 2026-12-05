#!/bin/bash
# Resolve the checkout once for both the compiled icons and window treatment.
set -euo pipefail
script_dir="$(cd "$(dirname "$0")" && pwd)"
branch="$(git -C "$script_dir" symbolic-ref --quiet --short HEAD || true)"
ref="${GITHUB_REF:-}"
if [[ -z "$branch" && -z "$ref" ]]; then
    tag="$(git -C "$script_dir" describe --exact-match --tags HEAD 2>/dev/null || true)"
    [[ -z "$tag" ]] || ref="refs/tags/$tag"
fi
if [[ "$ref" == refs/tags/* ]]; then
    version='^refs/tags/mobius-desktop-v[0-9]+\.[0-9]+\.[0-9]+'
    if [[ "$ref" =~ ${version}-rc\.[1-9][0-9]*$ ]]; then lane=nightly
    elif [[ "$ref" =~ ${version}-dev\.[1-9][0-9]*$ ]]; then lane=dev
    elif [[ "$ref" =~ ${version}$ ]]; then lane=main
    else echo 'Unknown release tag' >&2; exit 1
    fi
    if [[ -n "$branch" && "$branch" != "$lane" ]]; then
        echo 'Checkout and release tag disagree' >&2; exit 1
    fi
    branch="$lane"
elif [[ -z "$branch" && "$ref" == refs/pull/* && "${ACTION:-}" != install ]]; then
    branch="${GITHUB_BASE_REF:-}"
elif [[ -z "$branch" && "$ref" == refs/heads/* ]]; then
    branch="${ref#refs/heads/}"
fi
case "$branch" in
    main|dev|nightly) ;;
    *) if [[ "${ACTION:-}" == install ]]; then
           echo "Cannot identify the release branch for this archive" >&2; exit 1
       fi
       branch=dev ;;
esac
if [[ -n "${CI:-}" && "${GITHUB_REF:-}" == refs/heads/* && "${GITHUB_REF#refs/heads/}" != "$branch" ]]; then
    echo "Checkout and CI branch disagree" >&2
    exit 1
fi
export SDKROOT="$(xcrun --sdk macosx --show-sdk-path)"
# Preserve unchanged asset timestamps for incremental Xcode builds.
staged="$(mktemp -d "${TMPDIR:-/tmp}/mobius-channel.XXXXXX")"
trap 'rm -rf "$staged"' EXIT
xcrun --sdk macosx swift "$script_dir/channel-art.swift" "$1" "$staged" "$branch"
mkdir -p "$2"
rsync -rc --delete "$staged/" "$2/"
