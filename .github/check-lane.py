"""Read-only branch policy used in PR checks, push audits and release preflights."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys

LANES = {"dev": "dev", "nightly": "nightly", "main": "prod"}
PROMOTIONS = {("dev", "nightly"), ("nightly", "main")}
BACKMERGES = {(b, a) for a, b in PROMOTIONS}
HEADER = re.compile(r'(?m)^!\[möbius (?:Dev|Nightly|Prod) preview\]\(assets/channels/(?:dev|nightly|prod)\.png\)(?=\r?$)')


def fail(reason):
    raise SystemExit(reason)


def output(*cmd):
    return subprocess.check_output(cmd, text=True).strip()


def in_history(commit, head):
    status = subprocess.run(["git", "merge-base", "--is-ancestor", commit, head]).returncode
    if status not in (0, 1):
        fail("Cannot verify commit ancestry")
    return status == 0


def readme(text, branch):
    lane = LANES[branch]
    if not Path(f"assets/channels/{lane}.png").is_file():
        fail(f"Missing README artwork for {lane}")
    replacement = f"![möbius {lane.title()} preview](assets/channels/{lane}.png)"
    rendered, count = HEADER.subn(replacement, text)
    if count != 1 or text[:text.index("![möbius")].strip():
        fail("Expected one channel preview at the top of README.md")
    return rendered


def api_pages(path):
    return json.loads(output("gh", "api", "--paginate", "--slurp", path))


def urgent(head):
    return head.startswith(("hotfix/", "security/"))


def check_pr(pr, repo):
    base, head = pr["base"], pr["head"]
    src, dest = head["ref"], base["ref"]
    internal = head["repo"] and head["repo"]["full_name"] == repo
    if dest not in LANES:
        fail("Unknown destination branch")
    # One-time installation on the two pre-policy revisions. No release or application files.
    bootstrap = {'main': '52c0bf1192ac4234bac6a7484e53f610dd0da9f1', 'nightly': '062e0bb8027a883d5f11d2bfdb369a94e37f53fe'}
    if internal and src == f"ci/install-gates-{dest}" and bootstrap.get(dest) == base["sha"]:
        paths = set(output("git", "diff", "--name-only", base["sha"], head["sha"]).splitlines())
        if in_history(base["sha"], head["sha"]) and paths and paths <= {'.github/check-lane.py', '.github/test-lanes.py', '.github/workflows/ci.yml', '.github/workflows/contribution.yml', '.github/workflows/desktop-ci.yml'}:
            return
    if internal and src.startswith("promote/"):
        match = re.fullmatch(r"promote/(dev|nightly|main)-to-(dev|nightly|main)/([0-9a-f]{40})", src)
        if not match or match[2] != dest:
            fail("Invalid prepared promotion name")
        source, _, candidate = match.groups()
        if (source, dest) not in PROMOTIONS | BACKMERGES:
            fail("Prepared contributions must follow the promotion or backmerge path")
        if output("git", "show", "-s", "--format=%P", head["sha"]) != candidate or not in_history(candidate, f"origin/{source}"):
            fail("Prepared contribution must be one commit on the named source revision")
        paths = output("git", "diff", "--name-only", candidate, head["sha"])
        before = subprocess.check_output(["git", "show", candidate + ":README.md"]).decode()
        after = subprocess.check_output(["git", "show", head["sha"] + ":README.md"]).decode()
        if paths not in ("", "README.md") or readme(before, dest) != after:
            fail("Prepared contribution changed more than the destination README preview")
        src = source
    if (src, dest) in PROMOTIONS and internal:
        # Squash-merging a sync PR loses the ancestry proof for the actual fix.
        for page in api_pages(f"repos/{repo}/pulls?state=closed&base={dest}&per_page=100"):
            for old in page:
                if (old["merged_at"] and urgent(old["head"]["ref"])
                        and in_history(old["merge_commit_sha"], base["sha"])
                        and not in_history(old["merge_commit_sha"], head["sha"])):
                    fail(f"Bring urgent fix #{old['number']} back before promoting")
        return
    if (src, dest) in BACKMERGES and internal:
        return
    if dest == "dev" and (not internal or src not in LANES):
        return
    labels = {label["name"] for label in pr["labels"]}
    if internal and urgent(src) and "urgent-fix" in labels and in_history(base["sha"], head["sha"]):
        if not output("git", "rev-list", "--merges", f"{base['sha']}..{head['sha']}"):
            return
    fail(f"Invalid route {src} → {dest}. Develop on dev, promote through nightly, or use a labeled urgent fix based on the target.")


def check_tip(repo, branch, sha, before=None):
    if branch == "dev" and before is None:
        return
    parents = output("git", "show", "-s", "--format=%P", sha).split()
    if not parents or before and parents[0] != before:
        fail("Expected one reviewed merge or squash on the previous destination tip")
    parent = parents[0]
    for page in api_pages(f"repos/{repo}/commits/{sha}/pulls?per_page=100"):
        for pr in page:
            if pr["base"]["ref"] == branch and pr["merged_at"] and pr["merge_commit_sha"] == sha:
                # For merged PRs use the actual pre-merge target, independent of later branch updates.
                pr["base"]["sha"] = parent
                if urgent(pr["head"]["ref"]) and subprocess.run(
                    ["git", "cat-file", "-e", pr["head"]["sha"] + "^{commit}"], stderr=subprocess.DEVNULL
                ).returncode:
                    subprocess.run(["git", "fetch", "--quiet", "origin", f"refs/pull/{pr['number']}/head"], check=True)
                check_pr(pr, repo)
                if (pr["head"]["ref"].startswith("promote/") or (pr["head"]["ref"], branch) in PROMOTIONS | BACKMERGES) and pr["head"]["sha"] not in parents[1:]:
                    fail("Use a merge commit for promotions and backmerges to preserve ancestry")
                return
    fail(f"{sha} did not arrive through a merged PR targeting {branch}")


def run(args):
    cmd, *rest = args
    if cmd == "preview":
        sys.stdout.buffer.write(readme(sys.stdin.buffer.read().decode(), rest[0]).encode())
        return
    if cmd == "verify-readme":
        text = Path("README.md").read_bytes().decode()
        if readme(text, rest[0]) != text:
            fail("README preview belongs to another branch")
        return
    if cmd == "version":
        branch, version = rest
        base = r"(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)"
        suffix = {"main": "", "dev": r"-dev\.[1-9]\d*", "nightly": r"-rc\.[1-9]\d*"}[branch]
        if not re.fullmatch(base + suffix, version):
            fail(f"Version {version} does not belong to {branch}")
        return
    repo = os.environ["GITHUB_REPOSITORY"]
    if cmd == "tip":
        check_tip(repo, *rest)
        return
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    if "pull_request" in event:
        check_pr(event["pull_request"], repo)
    elif event["ref"] != "refs/heads/dev":
        if event.get("forced") or event.get("deleted") or event.get("created"):
            fail("Unexpected creation, deletion or force push on a release branch")
        check_tip(repo, event["ref"].removeprefix("refs/heads/"), event["after"], event["before"])


if __name__ == "__main__":
    run(sys.argv[1:])
