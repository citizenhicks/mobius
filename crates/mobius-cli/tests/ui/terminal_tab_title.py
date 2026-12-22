"""Real CLI end-to-end PTY test for redesigned terminal tab titles and Apple Intelligence naming.

Drives the real `mobius` and `mobius-gateway` binaries with isolated state, capturing raw
OSC 0 (tab title), OSC 7501 (Program Status Protocol), and OSC 9;4 (progress) sequences.

Usage: python3 terminal_tab_title.py <fresh evidence directory> <binary directory>
Requires Python 3.11+. Retains raw OSC trace and binary hashes on failure too.
"""
import fcntl
import hashlib
import json
import os
import platform
import pty
import re
import select
import struct
import subprocess
import sys
import termios
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from command_gateway import bootstrap, wait_for_listener

OSC_0_RE = re.compile(rb"\x1b\]0;([^\x07\x1b]*)(?:\x07|\x1b\\)")
OSC_7501_RE = re.compile(rb"\x1b\]7501;([^\x07\x1b]*)(?:\x07|\x1b\\)")
OSC_9_4_RE = re.compile(rb"\x1b\]9;4;([^\x07\x1b]*)(?:\x07|\x1b\\)")


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        prompt = body.get("messages", [{}])[-1].get("content", "")
        if isinstance(prompt, list):
            prompt = " ".join(part.get("text", "") for part in prompt if isinstance(part, dict))
        # Delay slightly so working moon status sequences are observably emitted.
        time.sleep(0.35)
        reply = (
            "I fixed the SQLite checkpoint migration crash by validating schema versions "
            f"before opening older sessions. (echo: {prompt.strip()})"
        )
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        packet = json.dumps({"choices": [{"index": 0, "delta": {"content": reply}}]})
        self.wfile.write(f"data: {packet}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


class PtyClient:
    def __init__(self, binary: Path, cwd: Path, env: dict[str, str]):
        master, slave = pty.openpty()
        winsize = struct.pack("HHHH", 32, 110, 0, 0)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, winsize)
        self.master = master
        self.proc = subprocess.Popen(
            [str(binary)],
            cwd=cwd,
            env=env,
            stdin=slave,
            stdout=slave,
            stderr=slave,
            close_fds=True,
        )
        os.close(slave)
        self.buf = bytearray()

    def pump(self, timeout: float = 0.05) -> None:
        r, _, _ = select.select([self.master], [], [], timeout)
        if r:
            try:
                chunk = os.read(self.master, 65536)
                if chunk:
                    self.buf.extend(chunk)
            except OSError:
                pass

    def osc0(self) -> list[str]:
        return [m.group(1).decode("utf-8", errors="replace") for m in OSC_0_RE.finditer(self.buf)]

    def osc7501(self) -> list[str]:
        return [m.group(1).decode("utf-8", errors="replace") for m in OSC_7501_RE.finditer(self.buf)]

    def osc9_4(self) -> list[str]:
        return [m.group(1).decode("utf-8", errors="replace") for m in OSC_9_4_RE.finditer(self.buf)]

    def wait_until(self, predicate, description: str, timeout: float = 20.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.pump(0.05)
            value = predicate()
            if value:
                return value
        raise AssertionError(
            f"Timed out waiting for {description}.\n"
            f"OSC 0: {self.osc0()}\n"
            f"OSC 7501: {self.osc7501()}\n"
            f"OSC 9;4: {self.osc9_4()}"
        )

    def send(self, data: bytes) -> None:
        os.write(self.master, data)

    def close(self) -> None:
        try:
            if self.proc.poll() is None:
                self.proc.terminate()
                self.proc.wait(timeout=5)
        finally:
            try:
                os.close(self.master)
            except OSError:
                pass


def main(root: Path, binaries: Path) -> None:
    os.umask(0o077)
    root.mkdir(parents=True, exist_ok=True)
    _, gateway_binary, env, _, port = bootstrap(root, binaries)
    env.update(HOME=str(root), TERM="xterm-256color")
    cli = binaries / "mobius"
    project = root / "project-secret-folder"
    project.mkdir()

    upstream = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    worker = threading.Thread(target=upstream.serve_forever, daemon=True)
    worker.start()

    outcome = "failed"
    osc0_log: list[str] = []
    osc7501_log: list[str] = []
    osc9_4_log: list[str] = []
    pty_client = None
    with (root / "gateway.log").open("w") as log:
        gateway = subprocess.Popen(
            [gateway_binary, "serve"], env=env, cwd=root, stdout=log, stderr=log
        )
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

            pty_client = PtyClient(cli, project, env)

            # 1. Empty new chat shows moon + "New chat", never "möbius • <folder>".
            pty_client.wait_until(
                lambda: "⢕⡷ New chat" in pty_client.osc0(),
                "initial '⢕⡷ New chat' tab title",
            )
            assert all("project-secret-folder" not in t for t in pty_client.osc0()), pty_client.osc0()
            assert all("möbius •" not in t for t in pty_client.osc0()), pty_client.osc0()

            # 2. Submit a descriptive first prompt.
            prompt = "Help me fix the SQLite checkpoint migration crash on startup"
            pty_client.send(prompt.encode("utf-8") + b"\r")

            # Working progress and preview title should appear immediately.
            pty_client.wait_until(
                lambda: any("state=working" in s for s in pty_client.osc7501()),
                "OSC 7501 working state",
            )
            pty_client.wait_until(
                lambda: any("3;0" == s for s in pty_client.osc9_4()),
                "OSC 9;4 indeterminate progress",
            )
            pty_client.wait_until(
                lambda: any("Help me fix the SQLite" in t for t in pty_client.osc0()),
                "first-message preview in OSC 0",
            )

            # Wait for the turn to complete.
            pty_client.wait_until(
                lambda: any("state=done" in s for s in pty_client.osc7501()),
                "OSC 7501 done state",
            )

            # On Apple Silicon macOS 26+, wait briefly for Apple Intelligence to rename the session.
            if platform.system() == "Darwin" and platform.machine() == "arm64":
                major = int(platform.mac_ver()[0].split(".")[0])
                if major >= 26:
                    ai_title = pty_client.wait_until(
                        lambda: next(
                            (
                                t
                                for t in reversed(pty_client.osc0())
                                if t.startswith("⢕⡷ ")
                                and t != "⢕⡷ New chat"
                                and t != "⢕⡷ möbius"
                                and not t.startswith("⢕⡷ Help me fix the SQLite")
                            ),
                            None,
                        ),
                        "Apple Intelligence session title in OSC 0",
                        timeout=20.0,
                    )
                    assert "möbius •" not in ai_title, ai_title
                    assert "project-secret-folder" not in ai_title, ai_title
                    print(f"Apple Intelligence named session: {ai_title!r}")

            # 3. Manual /rename immediately updates OSC 0 and OSC 7501.
            pty_client.send(b"/rename Custom Tab Name\r")
            pty_client.wait_until(
                lambda: "⢕⡷ Custom Tab Name" in pty_client.osc0(),
                "manual /rename in OSC 0",
            )
            pty_client.wait_until(
                lambda: any(":title=Custom Tab Name" in s for s in pty_client.osc7501()),
                "manual /rename in OSC 7501",
            )

            # 4. Exit cleanly and verify terminal status is cleared.
            pty_client.send(b"/exit\r")
            pty_client.wait_until(
                lambda: "state=clear" in pty_client.osc7501() and "" in pty_client.osc0(),
                "OSC clear sequences on exit",
            )
            pty_client.proc.wait(timeout=10)

            assert all("project-secret-folder" not in t for t in pty_client.osc0()), pty_client.osc0()
            assert all("möbius •" not in t for t in pty_client.osc0()), pty_client.osc0()
            outcome = "passed"
        finally:
            if pty_client is not None:
                osc0_log = pty_client.osc0()
                osc7501_log = pty_client.osc7501()
                osc9_4_log = pty_client.osc9_4()
                pty_client.close()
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
                json.dumps(
                    {
                        "outcome": outcome,
                        "sha256": hashes,
                        "osc0": osc0_log,
                        "osc7501": osc7501_log,
                        "osc9_4": osc9_4_log,
                    },
                    indent=2,
                    ensure_ascii=False,
                )
            )
    print("PASS: terminal tab title shows moon indicator + session name only (with Apple Intelligence naming & /rename)")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
