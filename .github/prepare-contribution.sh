#!/bin/bash
# Prepare the reviewed source SHA without touching the working tree or pushing a release branch.
set -euo pipefail
source_branch="${GITHUB_REF_NAME:-$(git branch --show-current)}"
dest="${1:?Pass the destination branch}"
case "$source_branch:$dest" in
  dev:nightly|nightly:main|main:nightly|nightly:dev) ;;
  *) echo "Invalid promotion or backmerge: $source_branch to $dest" >&2; exit 1 ;;
esac
repo="${GITHUB_REPOSITORY:-$(gh repo view --json nameWithOwner --jq .nameWithOwner)}"
candidate="$(git rev-parse HEAD)"
test "$(git ls-remote origin "refs/heads/$source_branch" | cut -f1)" = "$candidate" || {
    echo 'Run from the current published source revision.' >&2; exit 1;
}
topic="promote/$source_branch-to-$dest/$candidate"
if [[ -z "$(git ls-remote origin "refs/heads/$topic")" ]]; then
    scratch="$(mktemp -d)"
    trap 'rm -rf "$scratch"' EXIT
    export GIT_INDEX_FILE="$scratch/index"
    git read-tree "$candidate"
    blob="$(git show "$candidate:README.md" | python3 .github/check-lane.py preview "$dest" | git hash-object -w --stdin)"
    git update-index --cacheinfo "100644,$blob,README.md"
    commit="$(git commit-tree "$(git write-tree)" -p "$candidate" -m "Prepare $source_branch for $dest")"
    git push origin "$commit:refs/heads/$topic"
fi
if [[ -z "$(gh pr list --repo "$repo" --head "$topic" --base "$dest" --state all --json number --jq '.[0].number // empty')" ]]; then
    echo "Prepared comparison at https://github.com/$repo/compare/$dest...$topic?expand=1"
    gh pr create --repo "$repo" --head "$topic" --base "$dest" --title "Bring $source_branch to $dest" \
        --body "Candidate $candidate from $source_branch with the $dest README preview. Merge after the destination checks pass."
fi
