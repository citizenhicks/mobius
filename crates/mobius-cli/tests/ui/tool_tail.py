"""Real CLI regression: a background sink must not resurrect a finished tool tail.

Usage: python3 tool_tail.py <fresh evidence directory> <binary directory>
Requires Python 3.11+ and tmux. Retains trace and binary hashes on failure too.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from command_gateway import bootstrap, wait_for_listener
from gateway_settings import Terminal


TRIGGER = "Exercise stale tool tail"
READY = "TAIL-CALL-RETURNED"
DRAINED = "TAIL-BACKGROUND-DRAINED"
COMMAND = (
    "printf 'initial-tail-output\\n'; "
    "while [ ! -f release-output ]; do sleep 0.05; done; "
    "printf 'late-tail-output\\n'; touch output-emitted"
)


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        messages = json.dumps(body.get("messages", []))
        with self.server.lock:
            first = TRIGGER in messages and not self.server.used_tool and body.get("tools")
            if first:
                self.server.used_tool = True
            self.server.calls.append(body)
        if first:
            delta = {"tool_calls": [{"index": 0, "id": "tail-tool", "function": {
                "name": "bash", "arguments": json.dumps({
                    "command": COMMAND, "timeout_ms": 1000,
                })}}]}
        else:
            # Completion notices are sent only after the backend has drained output.
            text = DRAINED if "was stopped" not in messages and "exited with code" in messages else READY
            delta = {"content": text if TRIGGER in messages else "TAIL-SEED-READY"}
        response = ("data: " + json.dumps({"choices": [{"index": 0, "delta": delta}]})
                    + "\n\ndata: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        self.wfile.write(response)


def wait_for_marker(path):
    deadline = time.monotonic() + 15
    while not path.exists():
        if time.monotonic() > deadline:
            raise AssertionError(f"Command never wrote {path.name}")
        time.sleep(.03)


def assert_no_tail(screen):
    # A folded durable tool group may say "Tools · 1 calls"; the transient
    # capability widget has a standalone Tools heading and must not survive.
    assert not re.search(r"^\s*(?:[^\w\s]+\s*)?Tools\s*$", screen, re.MULTILINE), "Orphan Tools widget"
    assert not re.search(r"^\s*late-tail-output\s*$", screen, re.MULTILINE), "Late live output survived"


def main(root, binaries):
    os.umask(0o077)
    root.mkdir(mode=0o700, exist_ok=True)
    cli = binaries / "mobius"
    gateway_binary = binaries / "mobius-gateway"
    hashes = {}
    for binary in (cli, gateway_binary):
        with binary.open("rb") as source:
            hashes[binary.name] = hashlib.file_digest(source, "sha256").hexdigest()
    outcome = "failed"
    ui = gateway = upstream = None
    calls = []
    try:
        state, gateway_path, env, _, port = bootstrap(root, binaries)
        env.update(HOME=str(root), TERM="xterm-256color", MOBIUS_REDUCED_MOTION="1")
        project = root / "project"
        project.mkdir()
        # The project must be a sibling of the gateway state, never its ancestor.
        assert not state.is_relative_to(project) and not project.is_relative_to(state)
        upstream = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
        upstream.lock = threading.Lock()
        upstream.used_tool = False
        upstream.calls = calls
        threading.Thread(target=upstream.serve_forever, daemon=True).start()
        with tempfile.TemporaryDirectory(prefix="tool-tail-ui-", dir="/tmp") as sockets, (root / "gateway.log").open("w") as log:
            ui = Terminal(Path(sockets) / "tmux.sock", env, project, str(cli))
            gateway = subprocess.Popen([gateway_path, "serve"], env=env, cwd=root, stdout=log, stderr=log)
            try:
                wait_for_listener(gateway, port)
                subprocess.run([gateway_path, "register-provider", "--provider", "mistral",
                                "--model", "mistral-large-4-0", "--base-url",
                                f"http://127.0.0.1:{upstream.server_port}/v1", "--credential-stdin"],
                               env=env, input=b"fixture-only", check=True, capture_output=True)
                task = project / "task.txt"
                task.write_text("Seed the tool-tail regression session.")
                with (root / "seed.log").open("w") as seed:
                    subprocess.run([cli, "run", "mobius", task], cwd=project, env=env,
                                   check=True, timeout=45, stdout=seed, stderr=subprocess.STDOUT)
                assert calls and not upstream.used_tool, "Seed did not reach the fixture provider"
                with sqlite3.connect(f"file:{state}/checkpoints.sqlite3?mode=ro", uri=True) as db:
                    [(session,)] = db.execute("SELECT session_id FROM sessions WHERE first_user_message = ?",
                                             (task.read_text(),)).fetchall()
                ui.launch("resume", session)
                ui.wait("TAIL-SEED-READY")
                ui.wait("/ commands")
                ui.type(TRIGGER)
                ui.key("Enter")
                ui.wait("initial-tail-output")
                ui.wait(READY)
                before = ui.wait("/ commands")
                assert upstream.used_tool, "Provider did not emit the foreground bash call"
                assert not (project / "output-emitted").exists(), "Late output preceded call closure"
                assert_no_tail(before)
                ui.key("C-g")
                ui.wait("Background commands")
                ui.wait("Running · ")
                (project / "release-output").touch()
                wait_for_marker(project / "output-emitted")
                ui.trace.append({"observed": "output-emitted filesystem marker"})
                ui.wait("Completed · ")
                ui.wait("exited with code 0")
                ui.key("Escape")
                ui.wait(DRAINED)
                after = ui.wait("/ commands")
                assert_no_tail(after)
                # Force another real redraw after draining; do not sample a stale frame.
                ui.type("composer remains ready")
                assert_no_tail(ui.wait("composer remains ready"))
                outcome = "passed"
            finally:
                ui.trace.append({"final_screen": ui.command("capture-pane", "-p", "-t", "ui", check=False)})
                ui.command("kill-server", check=False)
                gateway.terminate()
                gateway.wait(timeout=10)
    finally:
        if upstream is not None:
            upstream.shutdown()
            upstream.server_close()
        (root / "terminal-trace.json").write_text(json.dumps({
            "outcome": outcome, "sha256": hashes, "command": COMMAND,
            "actions": ui.trace if ui else [],
        }, indent=2))
        (root / "provider-requests.json").write_text(json.dumps(calls, indent=2))
    print("PASS: ready composer, closed tool tail, delayed background output drained")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
