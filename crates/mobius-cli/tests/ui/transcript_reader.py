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
            command = "printf '" + "tool-result-line\\n" * 90 + "'"
            delta = {"tool_calls": [{"index": 0, "id": "reader-tool", "function": {
                "name": "bash", "arguments": json.dumps({"command": command})}}]}
            chunks = [delta]
        else:
            chunks = [{"content": SOURCE[i:i + 9]} for i in range(0, len(SOURCE), 9)]
        for delta in chunks:
            packet = json.dumps({"choices": [{"index": 0, "delta": delta}]})
            self.wfile.write(f"data: {packet}\n\n".encode())
            self.wfile.flush()
            time.sleep(.005)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()
        if "content" in chunks[0]:
            self.server.completed_responses += 1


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
    upstream.completed_responses = 0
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
                subprocess.run([cli, "run", "mobius", task], cwd=project, env=env,
                               check=True, timeout=45, stdout=seed, stderr=subprocess.STDOUT)
            with sqlite3.connect(f"file:{state}/checkpoints.sqlite3?mode=ro", uri=True) as db:
                [(session,)] = db.execute("SELECT session_id FROM sessions WHERE first_user_message = ?",
                                         (task.read_text(),)).fetchall()
            ui.launch("resume", session)
            screen = ui.wait("READER-END")
            ui.wait("/ commands")
            assert sum("tool-result-line" in line for line in screen.splitlines()) <= 4, "Tool preview is not bounded"
            assert "more rows" in screen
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
            ui.key("M-Enter")
            expanded = ui.wait("Hide details")
            assert sum("tool-result-line" in line for line in expanded.splitlines()) > 4
            ui.key("M-Enter", "C-End")
            ui.wait("READER-END")
            ui.key("C-t")
            ui.wait("READER-END")
            ui.key("C-y")
            ui.wait("Copy requested from terminal")
            assert copied(raw) == SOURCE
            ui.key("Escape")
            ui.command("resize-window", "-t", "ui", "-x", "52", "-y", "35")
            ui.wait("READER-END")
            ui.key("M-Enter")
            ui.wait("Hide details")
            ui.type("\x1b[<64;5;5M")
            ui.wait("latest · Ctrl+End")
            ui.key("C-End", "M-Enter")
            ui.wait("READER-END")
            ui.key("C-y")
            ui.wait("Copy requested from terminal")
            assert copied(raw) == SOURCE
            ui.type("Stream again")
            ui.key("Enter")
            deadline = time.monotonic() + 15
            while True:
                screen = ui.command("capture-pane", "-p", "-t", "ui")
                if upstream.completed_responses >= 2 and "READER-END" in screen and "ready" in screen:
                    break
                if time.monotonic() > deadline:
                    raise AssertionError("Streamed response did not finish")
                time.sleep(.03)
            ui.trace.append({"observed": "narrow streamed transcript", "screen": screen})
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
    print("PASS: bounded tools, full-source OSC52, Unicode mouse copy, disclosure, resize, streaming")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
