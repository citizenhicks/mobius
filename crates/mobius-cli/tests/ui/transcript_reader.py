"""Real CLI transcript smoke test, with isolated gateway, provider, HOME and tmux.

Usage: python3 transcript_reader.py <fresh evidence directory> <binary directory>
Requires Python 3.11+ and tmux. Retains traces and binary hashes on failure too.
"""
import base64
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


SOURCE = """Source-aware transcript 界 é

| Status | Path | Explanation |
|---|---|---|
| OK | crates/mobius-cli/src/frontend/tui/reader.rs | A compact status leaves room for readable prose. |
| WAIT | crates/mobius-cli/src/frontend/tui/runtime.rs | Streaming output remains canonical. |

```rust
    first();

    second();
```

READER-END
"""

REASONING = "**Inspecting workspace**\n\nChecking pwd and printing wide output rows."
REASONING_SUMMARY = "▸ ⢸ Inspecting workspace…"
SCRIPTS = (
    "print('ok')",
    "for i in range(1, 5): print(f'row-{i:080d}')",
)
FOLDED = "▸ 1 thought · 2 tool calls · "
OPEN = "▾ 1 thought · 2 tool calls · "
FOLLOWUP = "Stream again"


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if not self.server.used_tool and body.get("tools"):
            self.server.used_tool = True
            chunks = [
                {"content": [{"type": "thinking", "thinking": [
                    {"type": "text", "text": REASONING}], "closed": True}]},
                {"tool_calls": [
                    {"index": i, "id": f"reader00{i}", "function": {
                        "name": "execute_code", "arguments": json.dumps({"code": script})}}
                    for i, script in enumerate(SCRIPTS)
                ]},
            ]
        else:
            text = SOURCE
            if FOLLOWUP in json.dumps(body.get("messages", [])):
                text += "STREAM-END\n"
            chunks = [{"content": text[i:i + 9]} for i in range(0, len(text), 9)]
        for delta in chunks:
            packet = json.dumps({"choices": [{"index": 0, "delta": delta}]})
            self.wfile.write(f"data: {packet}\n\n".encode())
            self.wfile.flush()
            time.sleep(.005)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def click(ui, screen, label, occurrence=0):
    matches = [(i, s) for i, s in enumerate(screen.splitlines(), 1) if label in s]
    row, line = matches[occurrence]
    column = line.index(label) + 1
    ui.type(f"\x1b[<0;{column};{row}M\x1b[<0;{column};{row}m")


def assert_tool_rows(screen, header, calls):
    # From the flush-left heading up to the assistant message: no preview or wrapped rows.
    lines = screen.splitlines()
    start = next(i for i, line in enumerate(lines) if header in line)
    end = next(i for i, line in enumerate(lines) if "Source-aware" in line)
    assert lines[start].startswith(header) and lines[start][len(header):].strip(), lines[start]
    assert [line.strip() for line in lines[start + 1:end] if line.strip()] == calls


def exercise_tool_group(ui, raw):
    calls = [REASONING_SUMMARY, "▸ Python", "▸ Python"]
    folded = ui.wait(FOLDED)
    assert "Checking pwd and printing wide output rows." not in folded
    assert_tool_rows(folded, FOLDED, [])
    click(ui, folded, FOLDED)
    opened = ui.wait(REASONING_SUMMARY)
    assert_tool_rows(opened, OPEN, calls)
    click(ui, opened, REASONING_SUMMARY)
    thought = ui.wait("Checking pwd and printing wide output rows.")
    assert thought.count("▸ Python") == 2, "Opening thought expanded sibling tool calls"
    assert "Hide details" in thought
    ui.key("C-y")
    ui.wait("Copy requested from terminal")
    wait_copied(raw, REASONING)
    click(ui, thought, "Hide details")
    opened = ui.wait(REASONING_SUMMARY)
    assert_tool_rows(opened, OPEN, calls)
    click(ui, opened, "▸ Python", occurrence=1)
    details = ui.wait("Hide details")
    assert calls[0] in details and details.count("▸ Python") == 1, "Opening the second call expanded its siblings"
    assert [s.strip() for s in details.splitlines() if s.strip().startswith("row-")] == [
        f"row-{i:080d}" for i in range(1, 5)
    ], "Expanded call did not display its full output"
    click(ui, details, "Hide details")
    opened = ui.wait(REASONING_SUMMARY)
    assert_tool_rows(opened, OPEN, calls)
    click(ui, opened, OPEN)
    assert_tool_rows(ui.wait(FOLDED), FOLDED, [])


def copied(path):
    packets = re.findall(rb"52;c;([A-Za-z0-9+/=]+)\x07", path.read_bytes())
    assert packets, "No OSC 52 payload captured"
    return base64.b64decode(packets[-1]).decode()


def wait_copied(path, expected):
    deadline = time.monotonic() + 5
    while copied(path) != expected:
        if time.monotonic() > deadline:
            raise AssertionError(f"Expected copy {expected!r}, got {copied(path)!r}")
        time.sleep(.03)


def main(root, binaries):
    os.umask(0o077)
    state, gateway_binary, env, _, port = bootstrap(root, binaries)
    env.update(HOME=str(root), TERM="xterm-256color", MOBIUS_REDUCED_MOTION="1",
               SSH_CONNECTION="fixture-remote")
    cli = binaries / "mobius"
    project = root / "project"
    project.mkdir()
    upstream = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    upstream.used_tool = False
    worker = threading.Thread(target=upstream.serve_forever, daemon=True)
    worker.start()
    with tempfile.TemporaryDirectory(prefix="reader-ui-", dir="/tmp") as sockets, (root / "gateway.log").open("w") as log:
        ui = Terminal(Path(sockets) / "tmux.sock", env, project, str(cli))
        gateway = subprocess.Popen([gateway_binary, "serve"], env=env, cwd=root, stdout=log, stderr=log)
        outcome = "failed"
        try:
            wait_for_listener(gateway, port)
            subprocess.run([gateway_binary, "register-provider", "--provider", "mistral",
                            "--model", "mistral-large-4-0", "--base-url",
                            f"http://127.0.0.1:{upstream.server_port}/v1", "--credential-stdin"],
                           env=env, input=b"fixture-only", check=True, capture_output=True)
            task = project / "task.txt"
            task.write_text("Exercise transcript reading and copying.")
            with (root / "seed.log").open("w") as seed:
                subprocess.run([cli, "run", task], cwd=project, env=env,
                               check=True, timeout=45, stdout=seed, stderr=subprocess.STDOUT)
            with sqlite3.connect(f"file:{state}/checkpoints.sqlite3?mode=ro", uri=True) as db:
                [(session,)] = db.execute("SELECT session_id FROM sessions WHERE first_user_message = ?",
                                         (task.read_text(),)).fetchall()
            ui.launch("resume", session)
            ui.wait("READER-END")
            ui.wait("/ commands")
            raw = root / "terminal.raw"
            ui.command("set-option", "-g", "allow-passthrough", "on")
            ui.command("pipe-pane", "-t", "ui", f"cat > {raw}")
            ui.key("C-y")
            ui.wait("Copy requested from terminal")
            assert copied(raw) == SOURCE
            # Real SGR mouse hit-testing, not a synthetic state-level call.
            screen = ui.command("capture-pane", "-p", "-t", "ui")
            row, line = next((i + 1, s) for i, s in enumerate(screen.splitlines()) if "Source-aware" in s)
            column = line.index("Source-aware") + 1
            ui.type(f"\x1b[<0;{column};{row}M\x1b[<32;{column + 11};{row}M\x1b[<0;{column + 11};{row}m")
            ui.wait("Copy requested from terminal")
            wait_copied(raw, "Source-aware")
            column = line.index("界") + 1
            ui.type(f"\x1b[<0;{column};{row}M\x1b[<32;{column + 3};{row}M\x1b[<0;{column + 3};{row}m")
            wait_copied(raw, "界 é")
            exercise_tool_group(ui, raw)
            ui.command("resize-window", "-t", "ui", "-x", "52", "-y", "35")
            ui.wait("READER-END")
            ui.key("M-Enter")
            ui.wait("Hide details")
            ui.type("\x1b[<64;5;5M")
            ui.wait("latest · Ctrl+End")
            ui.key("C-End", "M-Enter")
            click(ui, ui.wait("READER-END"), "Source-aware")
            ui.key("C-y")
            ui.wait("Copy requested from terminal")
            wait_copied(raw, SOURCE)
            # The retired Ctrl-T shortcut must leave the main composer usable.
            ui.key("C-t")
            ui.type(FOLLOWUP)
            ui.wait(FOLLOWUP)
            ui.key("Enter")
            ui.wait("STREAM-END")
            assert "STREAM-END" in ui.wait("ready")
            outcome = "passed"
        finally:
            ui.command("kill-server", check=False)
            gateway.terminate()
            gateway.wait(timeout=10)
            upstream.shutdown()
            upstream.server_close()
            worker.join()
            hashes = {}
            for binary in [cli, Path(gateway_binary)]:
                with binary.open("rb") as source:
                    hashes[binary.name] = hashlib.file_digest(source, "sha256").hexdigest()
            (root / "terminal-trace.json").write_text(json.dumps(
                {"outcome": outcome, "sha256": hashes, "actions": ui.trace}, indent=2))
    print("PASS: folded group and calls, mouse disclosure, full-source OSC52, Unicode copy, resize, streaming")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
