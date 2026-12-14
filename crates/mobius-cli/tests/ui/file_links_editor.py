"""Real CLI file-link and split-pane $EDITOR end-to-end test in an isolated tmux terminal.

Usage: python3 file_links_editor.py <fresh evidence directory> <binary directory>
Requires Python 3.11+ and tmux. Retains traces and binary hashes on failure too.
"""
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from command_gateway import bootstrap, wait_for_listener
from gateway_settings import Terminal


SOURCE = """Here are the results:

[Read the full research report](docs/completion.md)

Also check the [missing report](docs/does-not-exist.md).

LINKS-END
"""

INITIAL_FILE = "# Completion Report\n\nAll local experiments passed.\n"

MOCK_EDITOR_SCRIPT = """#!/usr/bin/env python3
import sys
from pathlib import Path

target = Path(sys.argv[-1])
content = target.read_text(encoding="utf-8")
sys.stdout.write("\\x1b[?1049h\\x1b[2J\\x1b[H")
sys.stdout.write("EDITOR-READY\\r\\n")
for line in content.splitlines():
    sys.stdout.write(line + "\\r\\n")
sys.stdout.write("APPEND> ")
sys.stdout.flush()

added = sys.stdin.readline()
if added:
    added = added.strip()
    if added and added != "QUIT":
        target.write_text(content + added + "\\n", encoding="utf-8")
sys.stdout.write("\\x1b[?1049l")
sys.stdout.flush()
"""


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for i in range(0, len(SOURCE), 11):
            packet = json.dumps({"choices": [{"index": 0, "delta": {"content": SOURCE[i:i + 11]}}]})
            self.wfile.write(f"data: {packet}\n\n".encode())
            self.wfile.flush()
            time.sleep(0.005)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def click(ui, screen, label):
    row, line = next((i, s) for i, s in enumerate(screen.splitlines(), 1) if label in s)
    column = line.index(label) + 1
    ui.type(f"\x1b[<0;{column};{row}M\x1b[<0;{column};{row}m")


def wait_absent(ui, label):
    deadline = time.monotonic() + 10
    while True:
        screen = ui.command("capture-pane", "-p", "-t", "ui")
        if label not in screen:
            ui.trace.append({"absent": label, "screen": screen.rstrip()})
            return screen
        if time.monotonic() > deadline:
            ui.trace.append({"still_present": label, "screen": screen.rstrip()})
            raise AssertionError(f"Expected {label!r} to disappear. See terminal-trace.json")
        time.sleep(0.03)


def copied(path):
    packets = re.findall(rb"52;c;([A-Za-z0-9+/=]+)\x07", path.read_bytes())
    assert packets, "No OSC 52 payload captured"
    return base64.b64decode(packets[-1]).decode()


def main(root, binaries):
    os.umask(0o077)
    state, gateway_binary, env, _, port = bootstrap(root, binaries)
    env.update(
        HOME=str(root),
        TERM="xterm-256color",
        MOBIUS_REDUCED_MOTION="1",
        SSH_CONNECTION="fixture-remote",
    )
    env.pop("VISUAL", None)

    editor_path = root / "mock-editor.py"
    editor_path.write_text(MOCK_EDITOR_SCRIPT, encoding="utf-8")
    editor_path.chmod(stat.S_IRWXU)
    env["EDITOR"] = str(editor_path)

    cli = binaries / "mobius"
    project = root / "project"
    docs = project / "docs"
    docs.mkdir(parents=True)
    report = docs / "completion.md"
    report.write_text(INITIAL_FILE, encoding="utf-8")

    upstream = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    worker = threading.Thread(target=upstream.serve_forever, daemon=True)
    worker.start()

    with tempfile.TemporaryDirectory(prefix="editor-ui-", dir="/tmp") as sockets, (root / "gateway.log").open("w") as log:
        socket_path = Path(sockets) / "tmux.sock"
        ui = Terminal(socket_path, env, project, str(cli))
        gateway = subprocess.Popen([gateway_binary, "serve"], env=env, cwd=root, stdout=log, stderr=log)
        outcome = "failed"
        try:
            wait_for_listener(gateway, port)
            subprocess.run(
                [
                    gateway_binary,
                    "register-provider",
                    "--provider",
                    "mistral",
                    "--model",
                    "mistral-large-4-0",
                    "--base-url",
                    f"http://127.0.0.1:{upstream.server_port}/v1",
                    "--credential-stdin",
                ],
                env=env,
                input=b"fixture-only",
                check=True,
                capture_output=True,
            )
            task = project / "task.txt"
            task.write_text("Share the report links.")
            with (root / "seed.log").open("w") as seed:
                subprocess.run(
                    [cli, "run", task],
                    cwd=project,
                    env=env,
                    check=True,
                    timeout=45,
                    stdout=seed,
                    stderr=subprocess.STDOUT,
                )
            with sqlite3.connect(f"file:{state}/checkpoints.sqlite3?mode=ro", uri=True) as db:
                [(session,)] = db.execute(
                    "SELECT session_id FROM sessions WHERE first_user_message = ?",
                    (task.read_text(),),
                ).fetchall()

            # 1. Verify clean link label rendering and full-Markdown copy.
            ui.launch("resume", session)
            screen = ui.wait("LINKS-END")
            ui.wait("/ commands")
            assert "Read the full research report" in screen
            assert "(docs/completion.md)" not in screen, f"Expected clean link label without raw path:\n{screen}"

            raw = root / "terminal.raw"
            ui.command("set-option", "-g", "allow-passthrough", "on")
            ui.command("pipe-pane", "-t", "ui", f"cat > {raw}")
            ui.key("C-y")
            ui.wait("Copy requested from terminal")
            assert copied(raw) == SOURCE

            # 2. Click the file link and verify the split pane hosts native $EDITOR.
            screen = ui.wait("Read the full research report")
            click(ui, screen, "Read the full research report")
            split = ui.wait("EDITOR-READY")
            assert "completion.md" in split
            assert "All local experiments passed." in split
            assert "Read the full research report" in split

            # 3. Toggle focus to chat with Ctrl+], type into composer, toggle back to editor.
            ui.key("C-]")
            ui.wait("Ctrl+] editor")
            ui.type("chat-draft")
            ui.wait("chat-draft")
            ui.key("C-]")
            ui.wait("Ctrl+] chat")

            # 4. Edit and save inside $EDITOR; verify pane closes cleanly and file is updated.
            ui.type("Edited inside Mobius split pane.")
            ui.key("Enter")
            wait_absent(ui, "EDITOR-READY")
            assert "Edited inside Mobius split pane." in report.read_text(encoding="utf-8")
            assert "chat-draft" in ui.wait("chat-draft")

            # 5. Click a missing file link and verify graceful recovery.
            screen = ui.wait("missing report")
            click(ui, screen, "missing report")
            ui.wait("File not found: docs/does-not-exist.md")

            # 6. Re-open the report and close it by clicking the × button in the editor tab.
            click(ui, ui.wait("Read the full research report"), "Read the full research report")
            split = ui.wait("EDITOR-READY")
            click(ui, split, "×")
            wait_absent(ui, "EDITOR-READY")
            ui.close()

            # 7. Launch with a real native terminal editor (nvim/vim/vi) if installed.
            native_editor = None
            if shutil.which("nvim"):
                native_editor = "nvim --clean"
            elif shutil.which("vim"):
                native_editor = "vim -Nu NONE -n"
            elif shutil.which("vi"):
                native_editor = "vi"
            if native_editor is not None:
                native_env = dict(env)
                native_env["EDITOR"] = native_editor
                ui_native = Terminal(socket_path, native_env, project, str(cli))
                ui_native.launch("resume", session)
                screen = ui_native.wait("Read the full research report")
                click(ui_native, screen, "Read the full research report")
                split = ui_native.wait("Edited inside Mobius split pane.")
                assert "completion.md" in split
                assert "Read the full research report" in split
                if native_editor.startswith("nvim"):
                    # Verify Neovim's background covers trailing spaces homogeneously (not just text cells).
                    styled = ui_native.command("capture-pane", "-e", "-p", "-N", "-t", "ui")
                    editor_rows = [
                        line.rsplit("│", 1)[1]
                        for line in styled.splitlines()[2:-3]
                        if "│" in line
                    ]
                    assert editor_rows, "Expected split-pane editor rows in styled capture"
                    text_row = next(r for r in editor_rows if "Edited inside Mobius split pane." in r)
                    tilde_row = next(r for r in editor_rows if "~" in r)
                    assert "\x1b[48;2;20;22;27m" in text_row and "\x1b[49m" not in text_row, (
                        f"Expected homogeneous nvim background across text row: {text_row!r}"
                    )
                    assert "\x1b[48;2;20;22;27m" in tilde_row and "\x1b[49m" not in tilde_row, (
                        f"Expected homogeneous nvim background across empty row: {tilde_row!r}"
                    )
                ui_native.key("Escape")
                ui_native.type(":q")
                ui_native.key("Enter")
                wait_absent(ui_native, "Edited inside Mobius split pane.")
                ui_native.type("after-native-editor")
                ui_native.wait("after-native-editor")
                ui_native.close()
                ui.trace.extend(ui_native.trace)

            # 8. Launch with a failing $EDITOR and verify clean error recovery.
            fail_env = dict(env)
            fail_env["EDITOR"] = "sh -c 'echo editor-crashed; exit 9'"
            ui_fail = Terminal(socket_path, fail_env, project, str(cli))
            ui_fail.launch("resume", session)
            screen = ui_fail.wait("Read the full research report")
            click(ui_fail, screen, "Read the full research report")
            ui_fail.wait("sh exited with status 9: editor-crashed")
            ui_fail.type("still-alive")
            ui_fail.wait("still-alive")
            ui_fail.close()

            # 8. Launch with $EDITOR unset and verify helpful recovery message.
            unset_env = dict(env)
            unset_env.pop("EDITOR", None)
            unset_env.pop("VISUAL", None)
            ui_unset = Terminal(socket_path, unset_env, project, str(cli))
            ui_unset.launch("resume", session)
            screen = ui_unset.wait("Read the full research report")
            click(ui_unset, screen, "Read the full research report")
            ui_unset.wait("No editor configured")
            ui_unset.close()

            ui.trace.extend(ui_fail.trace)
            ui.trace.extend(ui_unset.trace)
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
            (root / "terminal-trace.json").write_text(
                json.dumps({"outcome": outcome, "sha256": hashes, "actions": ui.trace}, indent=2)
            )
    print(
        "PASS: clean link labels, full-markdown copy, split-pane $EDITOR edit/save, "
        "Ctrl+] focus toggle, × close, missing-file recovery, failing/unset $EDITOR recovery"
    )


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
