"""Real CLI end-to-end smoke test for the Thinkingsand moon header, compact composer,
Tasks Centre (Esc / Ctrl-B), and full-screen Resume picker (/resume and `mobius resume`).

Usage: python3 resume_and_tasks_centre.py <fresh evidence directory> <binary directory>
Requires Python 3.11+ and tmux. Retains traces and binary hashes on failure too.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from command_gateway import bootstrap, wait_for_listener
from gateway_settings import Terminal


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        prompt = body.get("messages", [{}])[-1].get("content", "")
        if isinstance(prompt, list):
            prompt = " ".join(part.get("text", "") for part in prompt if isinstance(part, dict))
        reply = f"REPLY-FOR:{prompt.strip()}"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        packet = json.dumps({"choices": [{"index": 0, "delta": {"content": reply}}]})
        self.wfile.write(f"data: {packet}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def main(root, binaries):
    os.umask(0o077)
    root.mkdir(parents=True, exist_ok=True)
    _, gateway_binary, env, _, port = bootstrap(root, binaries)
    env.update(HOME=str(root), TERM="xterm-256color", MOBIUS_REDUCED_MOTION="1")
    cli = binaries / "mobius"
    project_a = root / "project-alpha"
    project_b = root / "project-beta"
    project_a.mkdir()
    project_b.mkdir()
    upstream = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    worker = threading.Thread(target=upstream.serve_forever, daemon=True)
    worker.start()

    with tempfile.TemporaryDirectory(prefix="resume-ui-", dir="/tmp") as sockets, (root / "gateway.log").open("w") as log:
        ui = Terminal(Path(sockets) / "tmux.sock", env, project_a, str(cli))
        gateway = subprocess.Popen([gateway_binary, "serve"], env=env, cwd=root, stdout=log, stderr=log)
        outcome = "failed"
        try:
            wait_for_listener(gateway, port)
            subprocess.run(
                [gateway_binary, "register-provider", "--provider", "mistral",
                 "--model", "mistral-large-4-0", "--base-url",
                 f"http://127.0.0.1:{upstream.server_port}/v1", "--credential-stdin"],
                env=env, input=b"fixture-only", check=True, capture_output=True,
            )

            # Seed two saved sessions in two different workspaces.
            for folder, text in [
                (project_a, "Alpha task inspect header"),
                (project_b, "Beta task separate workspace"),
            ]:
                task = folder / "task.txt"
                task.write_text(text)
                with (root / f"seed-{folder.name}.log").open("w") as seed:
                    subprocess.run([cli, "run", task], cwd=folder, env=env,
                                   check=True, timeout=45, stdout=seed, stderr=subprocess.STDOUT)

            # 1. Open interactive chat: verify Thinkingsand half-moon welcome header and compact composer.
            ui.launch()
            welcome = ui.wait("Esc tasks centre · /resume chats · /help")
            assert "⢕⣿⣷⣦⡀" in welcome, "Expected resting 16x16 Thinkingsand moon in welcome header"
            assert "⢰ möbius · ready" in welcome, "Expected compact shifted-dot composer top border"
            assert "⠸⠄" in welcome, "Expected compact shifted-dot composer bottom border"

            # 1b. Run /help and verify it opens a dismissible overlay without polluting the transcript.
            ui.type("/help")
            ui.key("Enter")
            help_screen = ui.wait("Help & commands")
            assert "Keyboard" in help_screen and "Commands" in help_screen
            ui.key("Escape")
            deadline = __import__("time").monotonic() + 10
            while "Help & commands" in ui.command("capture-pane", "-p", "-t", "ui"):
                if __import__("time").monotonic() > deadline:
                    raise AssertionError("Help overlay did not close on Escape")
                __import__("time").sleep(0.03)
            after_help = ui.wait("Esc tasks centre · /resume chats · /help")
            assert "Tasks Centre" not in after_help, "Closing Help with Esc must not open Tasks Centre"

            # 2. Press Esc while idle to open Tasks Centre split pane; verify grouping, pin, and open.
            ui.key("Escape")
            tasks_screen = ui.wait("Tasks Centre")
            assert "by Workspace" in tasks_screen
            assert "Needs you 0" in tasks_screen
            assert "Alpha task inspect header" in tasks_screen
            assert "56y ago" not in tasks_screen
            assert "s ago" in tasks_screen
            ui.key("g")
            bot_grouped = ui.wait("by Bot")
            assert "@mobius" in bot_grouped
            ui.key("g")
            ui.wait("by Workspace")
            # Move down to select Alpha task and pin it, then close with Esc.
            ui.key("Down", "p")
            ui.wait("Pinned")
            ui.key("Escape")
            # Wait until the Tasks Centre sidebar has closed.
            deadline = __import__("time").monotonic() + 10
            while "Tasks Centre" in ui.command("capture-pane", "-p", "-t", "ui"):
                if __import__("time").monotonic() > deadline:
                    raise AssertionError("Tasks Centre did not close on Escape")
                __import__("time").sleep(0.03)

            # 3. Open full-screen Resume via /resume, test filter, comfy, preview, and resume Alpha.
            ui.type("/resume")
            ui.key("Enter")
            resume_screen = ui.wait("Resume a previous session")
            assert "Filter:" in resume_screen and "Status:" in resume_screen and "Sort:" in resume_screen
            assert "Alpha task inspect header" in resume_screen
            assert "56y ago" not in resume_screen
            assert "s ago" in resume_screen
            # Toggle Cwd -> All via Tab then Right to see Beta too.
            ui.key("Tab", "Right")
            all_screen = ui.wait("Beta task separate workspace")
            assert "Alpha task inspect header" in all_screen
            # Toggle comfy mode (^o) and live preview (^t).
            ui.key("C-o")
            ui.wait("^o compact")
            ui.key("C-t")
            ui.wait("REPLY-FOR:")
            # Search for Alpha by title and press Enter to open it.
            ui.type("inspect")
            ui.wait("1 / 1")
            ui.key("Enter")
            resumed = ui.wait("REPLY-FOR:Alpha task inspect header")
            assert "Alpha task inspect header" in resumed
            ui.close()

            # 4. Launch `mobius resume` with no ID directly from the shell and open Beta.
            ui.launch("resume")
            standalone = ui.wait("Resume a previous session")
            assert "Type to search" in standalone
            ui.key("Tab", "Right")
            ui.wait("Beta task separate workspace")
            ui.type("separate")
            ui.wait("1 / 1")
            ui.key("Enter")
            beta_screen = ui.wait("REPLY-FOR:Beta task separate workspace")
            assert "Beta task separate workspace" in beta_screen
            ui.close()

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
    print("PASS: moon header, compact composer, Tasks Centre (Esc), /resume + `mobius resume` with preview")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
