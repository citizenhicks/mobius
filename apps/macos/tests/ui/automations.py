"""Exercise the regular desktop binary on an isolated loopback gateway with a recording model.

Run with a fresh evidence directory and binary directory (containing mobius-gateway, mobius-desktop, mobius).
Alternatively supply a running fixture directory, gateway executable, desktop executable and evidence directory.
The fixture exposes gateway/, accounts.json, connection.json (endpoint), and requests.jsonl (message lists).
An optional --external-sources also checks advertised tiles when the fixture exposes HTTPS.
The recording model should return "Automation fixture answered." and the Bot should be named mobius.
"""
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def main(fixture, gateway, desktop, evidence, *, external_sources=False, accounts=None):
    evidence.mkdir(mode=0o700, exist_ok=False)
    endpoint = json.loads((fixture / "connection.json").read_text())["endpoint"]
    if not endpoint.startswith("tcp://127.0.0.1:"):
        raise ValueError("Expected an isolated loopback gateway")
    env = {k: v for k, v in os.environ.items() if not k.startswith("MOBIUS_")}
    env.update(HOME=str(fixture), MOBIUS_GATEWAY_ENDPOINT=endpoint,
               MOBIUS_GATEWAY_STATE_DIR=str(fixture / "gateway"), MOBIUS_GATEWAY_TOKEN_FILE=str(accounts or fixture / "accounts.json"),
               MOBIUS_GATEWAY_NO_MENU_BAR="1")
    driver = evidence / "automations-driver"
    source = Path(__file__).with_suffix(".swift")
    subprocess.run(["swiftc", source, "-o", driver], check=True)
    def sha256(path):
        with path.open("rb") as file:
            return hashlib.file_digest(file, "sha256").hexdigest()

    (evidence / "identity.json").write_text(json.dumps({
        "git": subprocess.check_output(["git", "-C", source.parent, "rev-parse", "HEAD"], text=True).strip(),
        "sha256": {p.name: sha256(p) for p in [gateway, desktop, driver]},
    }, indent=2))

    def wait_for_pause():
        deadline = time.monotonic() + 6
        while True:
            with sqlite3.connect(f"file:{fixture}/gateway/bots.sqlite3?mode=ro", uri=True) as db:
                [(enabled,)] = db.execute("SELECT enabled FROM hook_bindings WHERE json_extract(selector_json,'$.custom_name')='macos-tests-finished'").fetchall()
            if not enabled:
                break
            if time.monotonic() >= deadline:
                raise AssertionError("The gateway did not pause the watch")
            time.sleep(.05)

    sender = []
    payload = b'{"result":"ok"}'
    model_log = fixture / "requests.jsonl"
    before = model_log.read_text().splitlines()
    draft = {}
    def send_before_saving():
        with sqlite3.connect(f"file:{fixture}/gateway/bots.sqlite3?mode=ro", uri=True) as db:
            [(setup, bot, name, received)] = db.execute("SELECT id,bot_id,name,received_at FROM watch_setups").fetchall()
            assert name == "macos-tests-finished", "Changing the event name left the old connection active"
            assert received is None, "Synthetic test marked a real sender as connected"
            assert json.loads(db.execute("SELECT state_json FROM catalog").fetchone()[0]).get("routines", []) == []
        sender.extend([gateway, "emit", "--bot", bot, "--name", "macos-tests-finished", "--receiver", setup])
        subprocess.run(sender, input=payload, env=env, check=True)
        with sqlite3.connect(f"file:{fixture}/gateway/bots.sqlite3?mode=ro", uri=True) as db:
            [(received,)] = db.execute("SELECT received_at FROM watch_setups WHERE id=?", (setup,)).fetchall()
            assert received is not None, "The actual sender was not recorded"
            assert db.execute("SELECT COUNT(*) FROM hook_outbox").fetchone() == (0,)
            assert json.loads(db.execute("SELECT state_json FROM catalog").fetchone()[0]).get("routines", []) == []
        assert model_log.read_text().splitlines() == before, "An unsaved watch started a turn"
        draft.update(setup=setup, received_at=received, unsaved_turns=0)
        (evidence / "draft-receipt.json").write_text(json.dumps(draft))

    def drive(*scenarios):
        with (evidence / "desktop.log").open("a") as log:
            app = subprocess.Popen([desktop], env=env, stdout=log, stderr=log)
            try:
                for scenario in ("overview", *scenarios):
                    result = subprocess.run([driver, str(app.pid), scenario, evidence],
                                            stdout=log, stderr=log, timeout=95)
                    result.check_returncode()
                    if scenario == "prepare":
                        send_before_saving()
                    if scenario == "pause":
                        wait_for_pause()
            finally:
                app.terminate()
                app.wait(timeout=15)
    if external_sources:
        drive("sources")
    drive("prepare", "save-received-watch", "schedule")
    with sqlite3.connect(f"file:{fixture}/gateway/bots.sqlite3?mode=ro", uri=True) as db:
        [(bot, routine)] = db.execute("SELECT bot_id,routine_id FROM hook_bindings WHERE json_extract(selector_json,'$.custom_name')='macos-tests-finished'").fetchall()
        assert routine == draft["setup"], "The saved watch discarded its sender"
    subprocess.run(sender, input=payload, env=env, check=True)
    deadline = time.monotonic() + 155
    while True:
        counts = {"watch": 0, "schedule": 0}
        for raw in (fixture / "requests.jsonl").read_text().split("\n")[:-1]:
            reports = [m for m in json.loads(raw) if m.get("role") == "user" and not str(m.get("content")).startswith("Current time:")]
            if reports:
                message = str(reports[-1].get("content"))
                if "macOS live watch" in message and "macos-tests-finished" in message:
                    counts["watch"] += 1
                if "macOS live schedule" in message and "schedule_due" in message:
                    counts["schedule"] += 1
        with sqlite3.connect(f"file:{fixture}/gateway/checkpoints.sqlite3?mode=ro", uri=True) as db:
            replies, = db.execute(
                "SELECT COUNT(*) FROM context_items WHERE session_id=? AND json_extract(item_json,'$.role')='assistant' "
                "AND json_extract(item_json,'$.content[0].text')=?",
                (f"persistent-{bot}", "Automation fixture answered."),
            ).fetchone()
        if counts == {"watch": 1, "schedule": 1} and replies == 2:
            break
        if max(counts.values()) > 1 or replies > 2 or time.monotonic() >= deadline:
            raise AssertionError(f"Unexpected model requests {counts}, persisted replies {replies}")
        time.sleep(.25)
    drive("reply")
    drive("pause")
    subprocess.run(sender, input=b'{"marker":"macos-paused-evidence"}', env=env, check=True)
    with sqlite3.connect(f"file:{fixture}/gateway/bots.sqlite3?mode=ro", uri=True) as db:
        status, = db.execute(
            "SELECT status FROM watch_deliveries WHERE routine_id=? ORDER BY id DESC LIMIT 1", (routine,)
        ).fetchone()
        (queued,) = db.execute(
            "SELECT COUNT(*) FROM hook_outbox o JOIN hook_events e ON e.id=o.event_id "
            "WHERE json_extract(e.event_json,'$.data.data.marker')='macos-paused-evidence'"
        ).fetchone()
        if status != "paused" or queued:
            raise AssertionError(f"Paused receiver reported {status} and queued {queued} actions")
    drive("verify-pause")
    counts["paused_event_actions"] = queued
    (evidence / "delivered.json").write_text(json.dumps(counts))


def isolated(root, binaries):
    # The public CLI and native UI suites share the actual gateway bootstrap and readiness check.
    sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "crates/mobius-cli/tests/ui"))
    from command_gateway import bootstrap, wait_for_listener

    root.mkdir(mode=0o700, exist_ok=False)
    fixture = root / "fixture"
    _, gateway_path, env, endpoint, port = bootstrap(fixture, binaries)
    env["HOME"] = str(fixture)
    log_path = fixture / "requests.jsonl"
    log_path.touch()
    lock = threading.Lock()

    class Recorder(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            messages = json.loads(self.rfile.read(int(self.headers["Content-Length"])))["messages"]
            with lock, log_path.open("a") as log:
                print(json.dumps(messages), file=log)
            content = {"choices": [{"delta": {"content": "Automation fixture answered."}}]}
            data = f"data: {json.dumps(content)}\n\ndata: [DONE]\n\n".encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    (fixture / "connection.json").write_text(json.dumps({"endpoint": endpoint}))
    with ThreadingHTTPServer(("127.0.0.1", 0), Recorder) as model, (fixture / "gateway.log").open("w") as log:
        threading.Thread(target=model.serve_forever, daemon=True).start()
        gateway = subprocess.Popen([gateway_path, "serve"], env=env, stdout=log, stderr=log)
        try:
            wait_for_listener(gateway, port)
            subprocess.run([gateway_path, "register-provider", "--provider", "mistral", "--model", "mistral-large-4-0",
                            "--base-url", f"http://127.0.0.1:{model.server_port}/v1", "--credential-stdin"],
                           input=b"loopback-test", env=env, check=True, stdout=log, stderr=log)
            project = fixture / "project"
            project.mkdir()
            task = project / "seed.txt"
            task.write_text("Seed the automation UI fixture.")
            subprocess.run([binaries / "mobius", "run", "mobius", task], cwd=project, env=env,
                           check=True, stdout=log, stderr=log, timeout=45)
            main(fixture, Path(gateway_path), binaries / "mobius-desktop", root / "evidence",
                 accounts=Path(env["MOBIUS_GATEWAY_TOKEN_FILE"]))
        finally:
            gateway.terminate()
            gateway.wait(timeout=15)


if __name__ == "__main__":
    arguments = sys.argv[1:]
    if len(arguments) == 2:
        isolated(*(Path(arg).resolve() for arg in arguments))
    else:
        external_sources = "--external-sources" in arguments
        main(*(Path(arg).resolve() for arg in arguments if arg != "--external-sources"), external_sources=external_sources)
