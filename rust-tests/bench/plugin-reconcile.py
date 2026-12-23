#!/usr/bin/env python3
"""Exercise actual standalone -reload and apt lifecycle commands offline.

Run after compiling the app and Legacy Worker with the supported SDKs:
    python3 rust-tests/bench/plugin-reconcile.py /abs/app /abs/worker

A local HTTP mirror is the only package source. Hide the negotiated reconcile
and unload capabilities (without synthesizing worker responses) for an equal
baseline. Synthetic plugins, temp directories and mock Telegram replay only.
"""
import argparse
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import threading

TARGET = "testreconcile"
SECOND = TARGET + "second"
SECOND_COMMAND = "reconcile_second"
ONE = "reconcile_v1"
TWO = "reconcile_v2"
SOURCE = '''from pagermaid.listener import listener

@listener(command={command!r}, description="Offline lifecycle probe")
async def probe(message):
    pass
'''
KEEPER = '''import asyncio, json, os, time
from pathlib import Path
from pagermaid.listener import listener
from pagermaid.hook import Hook

def mark(kind, event=None):
    with open("trace.jsonl", "a", encoding="utf-8") as out:
        print(json.dumps([kind, os.getpid(), time.monotonic_ns(), event]), file=out)

mark("import")
release = asyncio.Event()
job = None

@listener(command="bench_start")
async def start(message):
    global job
    async def pending():
        await release.wait()
        mark("publish")
    job = asyncio.create_task(pending())
    await asyncio.sleep(0)
    mark("start", message.id)

@listener(command="bench_mark")
async def checkpoint(message):
    mark("mark", message.id)

@listener(command="bench_next")
async def source_next(message):
    Path("mirror-version").write_text(message.arguments.strip())
    mark("next", message.id)

@listener(command="bench_batch_clean")
async def verify_batch_rollback(message):
    clean = not any(Path("plugins/" + name).exists() for name in
                    ("testreconcile.py", "testreconcilesecond.py",
                     "testreconcile.py.disabled", "testreconcilesecond.py.disabled"))
    mark("batch-clean" if clean else "batch-dirty", message.id)

@Hook.reload_preprocessor()
async def before_reload():
    mark("pre")
    if job is not None:
        job.cancel()
        await asyncio.gather(job, return_exceptions=True)

@listener(command="bench_finish")
async def finish(message):
    mark("finish", message.id)
    release.set()
    if job is not None:
        await asyncio.wait_for(job, 2)
'''


@contextmanager
def mirror(root, scenario):
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            version = int((root / "mirror-version").read_text())
            if self.path == "/list.json":
                data = json.dumps({"list": [{
                    "name": name, "version": version,
                    "des_short": "offline test", "supported": True,
                    "section": "fixture", "maintainer": "fixture", "size": "tiny"
                } for name in (TARGET, SECOND)]}).encode()
            elif self.path in {f"/{TARGET}/main.py", f"/{SECOND}/main.py"}:
                second = self.path == f"/{SECOND}/main.py"
                data = SOURCE.format(command=SECOND_COMMAND if second else ONE if version == 1 else TWO).encode()
                if version == 3 and (second or scenario != "batch"):
                    # Malformed candidate must not overwrite the installed version.
                    data = b"from pagermaid.listener import listener\nasync def broken("
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Content-Type", "application/json" if self.path.endswith(".json") else "text/plain")
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *_):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    worker = threading.Thread(target=server.serve_forever, daemon=True)
    worker.start()
    try:
        yield f"http://127.0.0.1:{server.server_port}/"
    finally:
        server.shutdown()
        server.server_close()
        worker.join()


def log_wire(direction, pid, frame):
    # The proxy only receives synthetic, temporary fixture messages.
    # Retain route ID + command, but not arbitrary RPC content.
    kind = frame.get("type")
    if kind == "dispatch" and frame.get("plugin") in (TARGET, SECOND):
        row = ["dispatch", pid, frame["id"], frame["event"]["id"], frame["handler"]]
    elif direction == "out" and kind == "result":
        row = ["result", pid, frame["id"], frame.get("error"), frame.get("propagation")]
    elif direction == "out" and kind == "ready":
        row = ["ready", pid, bool(frame.get("plugin_reconcile_v1")), bool(frame.get("plugin_unload_v1"))]
    else:
        return
    with open(os.environ["RECONCILE_WIRE_TRACE"], "a", encoding="utf-8") as out:
        print(json.dumps(row), file=out)
        registration_rows = frame.get("registrations", []) if kind == "ready" else (
            frame.get("reconcile", {}).get("snapshot", {}).get("registrations", []))
        for registration in registration_rows:
            if registration["plugin"] in (TARGET, SECOND):
                print(json.dumps(["register", pid, registration["handler"], registration["dialect"]]), file=out)


def proxy():
    worker = subprocess.Popen([os.environ["RECONCILE_REAL_WORKER"], *sys.argv[1:]],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def forward_input():
        try:
            for line in sys.stdin.buffer:
                log_wire("in", worker.pid, json.loads(line))
                worker.stdin.write(line)
                worker.stdin.flush()
        except (BrokenPipeError, ValueError):
            pass
        finally:
            worker.stdin.close()

    input_thread = threading.Thread(target=forward_input, daemon=True)
    input_thread.start()
    try:
        for line in worker.stdout:
            frame = json.loads(line)
            log_wire("out", worker.pid, frame)
            if frame.get("type") == "ready" and os.environ["RECONCILE_HOT"] == "0":
                frame.pop("plugin_unload_v1", None)
                frame.pop("plugin_reconcile_v1", None)
                line = (json.dumps(frame) + "\n").encode()
            sys.stdout.buffer.write(line)
            sys.stdout.buffer.flush()
    finally:
        try:
            worker.wait(timeout=8)
        except subprocess.TimeoutExpired:
            worker.terminate()
            worker.wait(timeout=8)
    return worker.returncode


def read_lines(path):
    if not path.is_file():
        return []
    return [json.loads(row) for row in path.read_text().splitlines()]


def run(app, host, dialect, hot, scenario):
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        (root / "plugins").mkdir()
        (root / "data").mkdir()
        (root / "plugins/keeper.py").write_text(KEEPER)
        (root / "mirror-version").write_text("1")
        # Seed the SDK view of the tested dialect before the first package is
        # installed. Cross-dialect first load may legitimately fall back.
        (root / "data/plugin_dialects.json").write_text(json.dumps({"keeper": dialect, TARGET: dialect, SECOND: dialect}))
        with mirror(root, scenario) as base:
            other = "modify" if dialect == "pyro" else "pyro"
            # The same localhost origin carries only our synthetic package.
            # Prefer the tested dialect; other feed is also local and harmless.
            (root / "data/config.yml").write_text(
                f"git_source: '{base}'\nplugin_sources: {{{dialect}: '{base}', {other}: '{base}'}}\n"
                f"plugin_dialects: {{{TARGET}: {dialect}, {SECOND}: {dialect}}}\n"
                f"git_ssh: 'https://github.com/TeamPGM/pagermaid-{dialect}.git'\n")
            env = {k: v for k, v in os.environ.items()
                   if k.lower() not in {"all_proxy", "http_proxy", "https_proxy"}}
            env.update(RECONCILE_REAL_WORKER=str(host), RECONCILE_HOT=str(int(hot)),
                       PGM_LANGUAGE="en", NO_PROXY="*", RECONCILE_WIRE_TRACE=str(root / "wire.jsonl"))
            commands = []
            operations = {}
            expected_dispatch = {}

            def event(command):
                commands.append(command)
                return len(commands)

            def measure(name, command):
                before = event("-bench_mark")
                action = event(command)
                after = event("-bench_mark")
                operations[name] = (before, action, after)

            def probe(command, version=None):
                event_id = event("-" + command)
                if version is not None:
                    expected_dispatch[event_id] = version
                return event_id

            event("-bench_start")
            if scenario == "batch":
                event("-bench_finish")
                event("-bench_next 3")
                measure("batch_failure", f"-apt install {TARGET} {SECOND}")
                probe(TWO)
                probe(SECOND_COMMAND)
                event("-bench_batch_clean")
                event("-bench_next 1")
                measure("batch_install", f"-apt install {TARGET} {SECOND}")
                probe(ONE, "batch-first")
                probe(SECOND_COMMAND, "batch-second")
            else:
                measure("install", f"-apt install {TARGET}")
                probe(ONE, "v1")
                event("-bench_next 2")
                measure("update", f"-apt update {TARGET}")
                probe(ONE)
                probe(TWO, "v2")
            if scenario == "lifecycle":
                measure("reload", f"-reload {TARGET}")
                probe(TWO, "reloaded")
                measure("disable", f"-apt disable {TARGET}")
                probe(TWO)
                measure("enable", f"-apt enable {TARGET}")
                probe(TWO, "enabled")
                measure("remove", f"-apt remove {TARGET}")
                probe(TWO)
                event("-bench_finish")
            elif scenario == "rollback":
                # No requirement that unsupported malformed source preserve a
                # pending job. The old command and source must remain intact.
                event("-bench_finish")
                event("-bench_next 3")
                measure("bad_update", f"-apt update {TARGET}")
                probe(TWO, "rolled-back")
            elif scenario == "global":
                # Explicit no-arg reload requests the global path; a keeper
                # with arbitrary startup side effects must conservatively reload.
                event("-bench_finish")
                measure("global", "-reload")
                probe(TWO, "global")
            elif scenario != "batch":
                raise ValueError(scenario)

            events = [dict(id=i, chat_id=101, sender_id=101, outgoing=True, text=text)
                      for i, text in enumerate(commands, 1)]
            event_path = root / "events.ndjson"
            event_path.write_text("\n".join(map(json.dumps, events)) + "\n")
            p = subprocess.run([app, "--root", root, "--legacy-host", Path(__file__).resolve(),
                                "replay", event_path], cwd=root, env=env, text=True,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=90)

        rows = read_lines(root / "trace.jsonl")
        wire = read_lines(root / "wire.jsonl")
        debug = (p.stdout, p.stderr, rows, wire)
        assert p.returncode == 0, debug
        actions = [json.loads(line)["action"] for line in p.stdout.splitlines()
                   if json.loads(line).get("type") == "action"]
        for operation, (_, action_id, _) in operations.items():
            replies = [a["text"] for a in actions if a.get("message_id") == action_id]
            assert replies, (operation, debug)
            if operation in {"batch_failure", "bad_update"}:
                assert any(any(term in text.lower() for term in ("could not", "failed", "rolled back")) for text in replies), debug
        if scenario == "lifecycle":
            assert not (root / "plugins" / (TARGET + ".py")).exists(), debug
            assert not (root / "plugins" / (TARGET + ".py.disabled")).exists(), debug
        elif scenario == "batch":
            assert [r[0] for r in rows].count("batch-clean") == 1, debug
            assert all(r[0] != "batch-dirty" for r in rows), debug
            for name, cmd in [(TARGET, ONE), (SECOND, SECOND_COMMAND)]:
                assert (root / "plugins" / (name + ".py")).read_text() == SOURCE.format(command=cmd), debug
        else:
            assert (root / "plugins" / (TARGET + ".py")).read_text() == SOURCE.format(command=TWO), debug

        dispatches = {r[3]: (r[1], r[2], r[4]) for r in wire if r[0] == "dispatch"}
        assert set(dispatches) == set(expected_dispatch), debug
        results = {(r[1], r[2]): r for r in wire if r[0] == "result"}
        for pid, req, _ in dispatches.values():
            assert results[pid, req][3] is None, debug
            assert results[pid, req][4] != "skipped", debug
        registrations = {(r[1], r[2]): r[3] for r in wire if r[0] == "register"}
        for pid, _, handler in dispatches.values():
            assert registrations[pid, handler] == dialect, debug
        if hot and scenario != "batch":
            # Old routes must not get reused when the candidate has a fresh module.
            versions = {v: dispatches[k] for k, v in expected_dispatch.items()}
            v1, v2 = versions["v1"], versions["v2"]
            assert v1[0] == v2[0] and v1[2] != v2[2], debug
            if scenario == "rollback":
                assert versions["rolled-back"] == v2 or (
                    versions["rolled-back"][0], versions["rolled-back"][2]
                ) == (v2[0], v2[2]), debug
                assert [r[0] for r in rows].count("pre") == 0, debug
            if scenario == "lifecycle":
                assert versions["reloaded"][0] == v2[0], debug
                assert versions["reloaded"][2] != v2[2], debug
                assert versions["enabled"][0] == v2[0], debug
                assert versions["enabled"][2] not in (v2[2], versions["reloaded"][2]), debug
                assert [r[0] for r in rows].count("import") == 1, debug
                assert [r[0] for r in rows].count("pre") == 0, debug
        if hot:
            assert [r[0] for r in rows].count("publish") == 1, debug

        # A marker is a genuine callback on the same app before/after the
        # operation. Captures the command and routing round trip; no startup time.
        checkpoints = {r[3]: r for r in rows if r[0] == "mark"}
        durations = {name: round((checkpoints[after][2] - checkpoints[before][2]) / 1e6, 2)
                     for name, (before, _, after) in operations.items()}
        if scenario == "global":
            before, _, after = operations["global"]
            assert checkpoints[before][1] != checkpoints[after][1], debug
            assert [r[0] for r in rows].count("pre") == (1 if hot else 3), debug
        if scenario == "batch":
            # Multiple owners remain a single full-generation transaction.
            before, _, after = operations["batch_install"]
            assert checkpoints[before][1] != checkpoints[after][1], debug
        if hot:
            eligible = set(operations) - {"bad_update", "global", "batch_failure", "batch_install"}
            for name in eligible:
                before, _, after = operations[name]
                assert checkpoints[before][1] == checkpoints[after][1], (name, debug)
        return durations


def main():
    if "RECONCILE_REAL_WORKER" in os.environ:
        return proxy()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path)
    parser.add_argument("worker", type=Path)
    parser.add_argument("--samples", type=int, default=3)
    parser.add_argument("--mode", choices=("both", "cold", "hot"), default="both")
    parser.add_argument("--scenario", choices=("lifecycle", "rollback", "global", "batch"), default="lifecycle")
    opts = parser.parse_args()
    assert 1 <= opts.samples <= 20
    def fingerprints():
        result = []
        for executable in (opts.app, opts.worker):
            digest = hashlib.sha256()
            with executable.open("rb") as binary:
                for chunk in iter(lambda: binary.read(1024 * 1024), b""):
                    digest.update(chunk)
            result.append(digest.hexdigest())
        return result
    baseline = fingerprints()
    samples = {}
    for i in range(opts.samples):
        for dialect in ("modify", "pyro"):
            for hot in ([False, True] if i % 2 == 0 else [True, False]):
                if opts.mode == "cold" and hot or opts.mode == "hot" and not hot:
                    continue
                result = run(opts.app.resolve(), opts.worker.resolve(), dialect, hot, opts.scenario)
                print(dialect, "hot" if hot else "cold", f"#{i+1}", result, flush=True)
                for op, duration in result.items():
                    samples.setdefault((dialect, hot, op), []).append(duration)
    assert fingerprints() == baseline, "app or worker rebuilt during the paired measurement"
    print(json.dumps({f"{d}/{'hot' if h else 'cold'}/{op}":
                      {"ms": v, "median_ms": statistics.median(v)}
                      for (d, h, op), v in samples.items()}, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
