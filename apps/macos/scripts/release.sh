#!/bin/bash
# Builds the signed, notarized desktop disk image in dist/.
# Publishing is separate (.github/workflows/desktop-release.yml); see docs/updates.md.
set -euo pipefail
app_dir="$(cd "$(dirname "$0")/.." && pwd)"
cd "$app_dir"
identity="${MOBIUS_SIGNING_IDENTITY:?Set MOBIUS_SIGNING_IDENTITY to a Developer ID Application identity}"
[[ "$identity" != - ]] || { echo 'A release needs a Developer ID identity, not ad-hoc signing' >&2; exit 1; }
provisioning_profile="${MOBIUS_PROVISIONING_PROFILE:?Set MOBIUS_PROVISIONING_PROFILE to the desktop Developer ID provisioning profile}"
python3 "$app_dir/scripts/provision-profile.py" "$provisioning_profile" "$app_dir/platform/Info.plist"
if [[ -n "${MOBIUS_NOTARY_KEY:-}" ]]; then
    notary=(--key "$MOBIUS_NOTARY_KEY" --key-id "${MOBIUS_NOTARY_KEY_ID:?}" --issuer "${MOBIUS_NOTARY_ISSUER:?}")
elif [[ -n "${MOBIUS_NOTARY_PROFILE:-}" ]]; then
    notary=(--keychain-profile "$MOBIUS_NOTARY_PROFILE")
else
    notary=(--apple-id "${MOBIUS_NOTARY_APPLE_ID:?Set notarization credentials, see docs/updates.md}"
        --team-id "${MOBIUS_NOTARY_TEAM_ID:?}" --password "${MOBIUS_NOTARY_PASSWORD:?}")
fi

version="$(cargo metadata --no-deps --format-version 1 |
    python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "mobius-desktop"))')"
tag="mobius-desktop-v$version"
dist="$app_dir/dist"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$dist"

MOBIUS_BUILD_PROFILE=desktop-release "$app_dir/scripts/bundle.sh" "$work/bundle"
app="$(readlink "$work/bundle/möbius.app")"
codesign -dv "$app" 2>&1 | grep 'flags=.*runtime' >/dev/null || { echo 'The bundle lacks the hardened runtime' >&2; exit 1; }

notarize() {
    local submission status id
    submission="$(xcrun notarytool submit "$1" "${notary[@]}" --wait --output-format json)"
    status="$(printf '%s' "$submission" | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')"
    if [[ "$status" != Accepted ]]; then
        id="$(printf '%s' "$submission" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')"
        xcrun notarytool log "$id" "${notary[@]}" >&2 || true
        echo "Notarization of $1 finished with status $status" >&2
        exit 1
    fi
}

# Staple the app before packing it into the separately notarized disk image.
ditto -c -k --keepParent "$app" "$work/notarize.zip"
notarize "$work/notarize.zip"
xcrun stapler staple "$app"
xcrun stapler validate "$app"
spctl --assess --type execute --verbose=2 "$app"
# The download people install from: a disk image to drag möbius into Applications, itself
# signed, notarized and stapled so it opens offline without a Gatekeeper prompt.
image="mobius-desktop-$version.dmg"
rm -f "$dist/$image"
uvx --from dmgbuild==1.6.7 dmgbuild -s "$app_dir/platform/resources/dmg-settings.py" \
    -D app="$app" möbius "$dist/$image"
codesign --force --sign "$identity" --identifier "mobius-desktop-${version%%.*}" --timestamp "$dist/$image"
notarize "$dist/$image"
xcrun stapler staple "$dist/$image"
xcrun stapler validate "$dist/$image"
spctl --assess --type open --context context:primary-signature --verbose=2 "$dist/$image"

(cd "$dist" && shasum -a 256 "$image" > "$image.sha256")
printf 'Release %s: %s\n' "$tag" "$dist/$image"
