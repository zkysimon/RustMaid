#!/usr/bin/env python3
"""Time the actual standalone -reload with the same 4/28 simple listeners on both SDKs.

python3 rust-tests/bench/global-reload.py /absolute/rustmaid /absolute/pagermaid-legacy-host
Optional: --sizes 28 --samples 7. Compare official and candidate binaries with identical
SDKs/fixtures. Cost includes two surrounding on-disk callback timestamps and routed dispatch.
This is a synthetic cohort, not a claim about arbitrary Python hooks, jobs, or dependencies.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile


def digest(program):
    h = hashlib.sha256()
    with program.open("rb") as binary:
        for chunk in iter(lambda: binary.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def run(app, worker, n, dialect, samples, lifecycle=False):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        plugins, data = root / "plugins", root / "data"
        plugins.mkdir()
        data.mkdir()
        names = [f"benchp{i}" for i in range(n)]
        for name in names:
            (plugins / (name + ".py")).write_text(
                'from pagermaid.listener import listener\n'
                'from time import monotonic_ns\n'
                f'@listener(command="{name}", description="static offline benchmark")\n'
                'async def probe(message):\n'
                f'    with open("calls", "a") as file: print("{name}", monotonic_ns(), file=file)\n'
            )
        if lifecycle:
            # A real pre-hook and post-hook force the full generation transaction.
            with (plugins / (names[0] + ".py")).open("a") as plugin:
                plugin.write("""
import os
from pagermaid.hook import Hook

def mark(phase):
    with open("hooks", "a") as out:
        print(phase, os.getpid(), file=out)

@Hook.reload_preprocessor()
async def before():
    mark("pre")

@Hook.load_success()
async def loaded():
    mark("loaded")
""")
        (data / "plugin_dialects.json").write_text(json.dumps(dict.fromkeys(names, dialect)))
        (data / "config.yml").write_text(
            "git_source: 'http://127.0.0.1:9/'\n"
            "plugin_sources: {modify: 'http://127.0.0.1:9/', pyro: 'http://127.0.0.1:9/'}\n"
        )
        commands = []
        for _ in range(samples + 1):
            commands.extend(["-" + names[0], "-reload", "-" + names[0]])
            commands.extend("-" + name for name in names)
        events = root / "events.ndjson"
        events.write_text("".join(
            json.dumps(dict(id=i, chat_id=101, sender_id=101, outgoing=True, text=cmd)) + "\n"
            for i, cmd in enumerate(commands, 1)
        ))
        env = {k: v for k, v in os.environ.items() if k.lower() not in {
            "http_proxy", "https_proxy", "all_proxy"
        }}
        env.update(PGM_LANGUAGE="en", NO_PROXY="*")
        result = subprocess.run([app, "--root", root, "--legacy-host", worker, "replay", events],
                                cwd=root, env=env, text=True, capture_output=True,
                                timeout=max(90, 15 * (samples + 1)), check=True)
        responses = [json.loads(line).get("action", {}) for line in result.stdout.splitlines()
                     if line.startswith("{")]
        calls = [line.split() for line in (root / "calls").read_text().splitlines()]
        if len(calls) != (n + 2) * (samples + 1):
            raise RuntimeError("a real callback was dropped or duplicated")
        elapsed, reply = [], None
        for i in range(samples + 1):
            off = i * (n + 2)
            block = calls[off:off + n + 2]
            if [row[0] for row in block] != [names[0], names[0], *names]:
                raise RuntimeError("unexpected actual callback order")
            mid = i * (n + 3) + 2
            reply = next((a["text"] for a in responses if a.get("message_id") == mid and
                          a.get("text", "").startswith("Reloaded ") and
                          a["text"].endswith(" handlers.")), None)
            if reply is None:
                raise RuntimeError("missing confirmed global reload, not timing a failure or progress edit")
            elapsed.append((int(block[1][1]) - int(block[0][1])) / 1_000_000)
        warm = elapsed[1:]
        pids = []
        if lifecycle:
            hooks = [line.split() for line in (root / "hooks").read_text().splitlines()]
            if [phase for phase, _ in hooks] != ["loaded"] + ["pre", "loaded"] * (samples + 1):
                raise RuntimeError("missing or duplicate reload hooks")
            pids = [int(pid) for phase, pid in hooks if phase == "loaded"]
        result = dict(dialect=dialect, plugins=n, samples_ms=[round(t, 2) for t in warm],
                      median_ms=round(statistics.median(warm), 2), final_reply=reply)
        if lifecycle:
            result["worker_pids"] = pids
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path)
    parser.add_argument("worker", type=Path)
    parser.add_argument("--lifecycle", action="store_true",
                        help="time full reloads with hooks and report each generation's worker PID")
    parser.add_argument("--sizes", type=int, nargs="+", default=[4, 28])
    parser.add_argument("--samples", type=int, default=7)
    args = parser.parse_args()
    if not 1 <= args.samples <= 30 or not all(1 <= n <= 100 for n in args.sizes):
        parser.error("use 1..30 samples and 1..100 listeners")
    app, worker = args.app.resolve(), args.worker.resolve()
    pinned = [digest(app), digest(worker)]
    print(json.dumps(dict(app_sha256=pinned[0], worker_sha256=pinned[1])), flush=True)
    for n in args.sizes:
        for dialect in ["modify", "pyro"]:
            print(json.dumps(run(app, worker, n, dialect, args.samples, args.lifecycle)), flush=True)
    if pinned != [digest(app), digest(worker)]:
        raise RuntimeError("binary changed during benchmark; discard results")


if __name__ == "__main__":
    main()
