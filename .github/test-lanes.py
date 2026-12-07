"""Offline policy regression cases. No repository or GitHub writes."""
import copy
import subprocess
from itertools import product
from pathlib import Path
import runpy
from unittest.mock import patch

# This suite also runs on documentation-only promotions.
framework = Path(__file__).resolve().parents[1]
private_roots = ["docs/", "apps/macos/docs/", "scripts/", ".mobius/", ".local/"]
private_paths = subprocess.check_output(["git", "-C", framework, "ls-files", "--", *private_roots], text=True)
if private_paths:
    raise SystemExit(f"Private operator files in the public Git tree:\n{private_paths}")
for directory in private_roots:
    subprocess.run(["git", "-C", framework, "check-ignore", "--no-index", "-q", directory + "private-file"], check=True)

policy = runpy.run_path(str(Path(__file__).with_name("check-lane.py")))
run = policy["run"]
check = policy["check_pr"]
scope = check.__globals__
repo = "example/project"
versions = {"dev": "0.18.0-dev.1", "nightly": "0.18.0-rc.1", "main": "0.18.0"}
for branch, offered in product(versions, repeat=2):
    try:
        run(["version", branch, versions[offered]])
    except SystemExit:
        assert offered != branch
    else:
        assert offered == branch

def route(src, dest, *, allowed, internal=True, labels=(), ancestry=True, outstanding=False):
    pr = {"base": {"ref": dest, "sha": "target"}, "head": {"ref": src, "sha": "candidate",
          "repo": {"full_name": repo if internal else "fork/project"}},
          "labels": [{"name": name} for name in labels]}
    previous = {"merged_at": "date", "head": {"ref": "hotfix/restore"}, "merge_commit_sha": "fix", "number": 7}
    def included(commit, head):
        return ancestry and (head == "target" or commit != "fix" or not outstanding)
    with patch.dict(scope, api_pages=lambda _: [[previous]], in_history=included, output=lambda *_: ""):
        try:
            check(copy.deepcopy(pr), repo)
        except SystemExit:
            assert not allowed, (src, dest)
        else:
            assert allowed, (src, dest)

for src, dest in (("dev","nightly"), ("nightly","main"), ("main","nightly"), ("nightly","dev")):
    route(src, dest, allowed=True)
    route(src, dest, internal=False, allowed=(dest == "dev"))
route("dev", "main", allowed=False)
route("dev", "nightly", outstanding=True, allowed=False)
route("feature", "dev", internal=False, allowed=True)
for dest in ("nightly", "main"):
    for prefix in ("hotfix", "security"):
        route(prefix + "/fix", dest, labels=["urgent-fix"], allowed=True)
    route("hotfix/fix", dest, allowed=False)
    route("hotfix/fix", dest, labels=["urgent-fix"], ancestry=False, allowed=False)
    route("hotfix/fix", dest, labels=["urgent-fix"], internal=False, allowed=False)
print("Verified branch routes, urgent fixes, release versions and README selection.")

# Exercise a prepared PR against a real Git tree. The header-only commit must pass
# and the same candidate carrying a source change must fail.
import os
import sys
import tempfile
with tempfile.TemporaryDirectory() as path:
    checker = Path(__file__).with_name("check-lane.py").resolve()
    root = Path.cwd()
    os.chdir(path)
    def git(*args):
        return subprocess.check_output(["git", *args], text=True).strip()
    try:
        git("init", "-q", "-b", "dev")
        git("config", "user.email", "test@example.invalid")
        git("config", "user.name", "Fixture")
        Path("assets/channels").mkdir(parents=True)
        for lane in policy["LANES"].values():
            Path(f"assets/channels/{lane}.png").touch()
        doc = Path("README.md")
        body = "\r\n\r\nMöbius\nFixture".encode()
        doc.write_bytes("![möbius Dev preview](assets/channels/dev.png)".encode() + body)
        for branch in versions:
            header = policy["readme"](doc.read_text(), branch)
            assert header == policy["readme"](header, branch)
        git("add", ".")
        git("commit", "-qm", "candidate")
        candidate = git("rev-parse", "HEAD")
        git("update-ref", "refs/remotes/origin/dev", candidate)
        preview = subprocess.check_output([sys.executable, checker, "preview", "nightly"], input=doc.read_bytes())
        assert preview == "![möbius Nightly preview](assets/channels/nightly.png)".encode() + body
        doc.write_bytes(preview)
        subprocess.run([sys.executable, checker, "verify-readme", "nightly"], check=True)
        git("commit", "-qam", "header")
        pr = {"base":{"ref":"nightly","sha":candidate}, "head":{"ref":f"promote/dev-to-nightly/{candidate}",
              "sha":git("rev-parse","HEAD"), "repo":{"full_name":repo}}, "labels":[]}
        with patch.dict(scope, api_pages=lambda _: []):
            check(pr, repo)
            Path("feature").touch()
            git("add", "feature")
            git("commit", "-q", "--amend", "--no-edit")
            pr["head"]["sha"] = git("rev-parse", "HEAD")
            try:
                check(pr, repo)
            except SystemExit:
                pass
            else:
                raise AssertionError("Prepared contribution contained an unrelated change")
            try:
                policy["check_tip"](repo, "nightly", pr["head"]["sha"], candidate)
            except SystemExit:
                pass
            else:
                raise AssertionError("Direct push to nightly was accepted")
    finally:
        os.chdir(root)
