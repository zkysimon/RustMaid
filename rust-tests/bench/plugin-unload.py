#!/usr/bin/env python3
"""Run the real app + legacy SDKs against an isolated, synthetic Telegram replay.

The paired mode disables ONLY the negotiated capability in a transparent worker
stdio proxy. The same binaries, fixtures, disk, CPython and proxy are used in
both directions. No Telegram credentials or Internet services are needed.
"""
import argparse
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile

PASSIVE = '''from pagermaid.listener import listener

@listener(command="retired_cmd")
async def passive(message):
    pass
'''
PRISTINE = '''from pagermaid.enums import Message
from pagermaid.listener import listener

@listener(command="retired_cmd", description="Synthetic lookup")
async def lookup(message: Message):
    getattr(message, "id", None)
'''
KEEPER = '''import asyncio, os, time
from pathlib import Path
from pagermaid.listener import listener
from pagermaid.hook import Hook

def mark(kind):
    with open("probe.jsonl", "a", encoding="utf-8") as out:
        import json
        print(json.dumps([kind, os.getpid(), time.monotonic_ns()]), file=out)

mark("import")
release = asyncio.Event()
job = None

@listener(command="begin_task")
async def begin(message):
    global job
    async def send_when_released():
        await release.wait()
        mark("publish")
    job = asyncio.create_task(send_when_released())
    await asyncio.sleep(0)
    mark("start")

@Hook.reload_preprocessor()
async def retiring():
    mark("pre")
    if job is not None:
        job.cancel()
        await asyncio.gather(job, return_exceptions=True)

@listener(command="finish_task")
async def finish(message):
    mark("finish")
    release.set()
    if job is not None:
        await asyncio.wait_for(job, 2)
'''

def run(app, shim, worker, dialect, capability, profile):
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        (root / "plugins").mkdir()
        (root / "data").mkdir()
        (root / "plugins/passive.py").write_text(PASSIVE if profile=="passive" else PRISTINE)
        (root / "plugins/keeper.py").write_text(KEEPER)
        (root / "data/plugin_dialects.json").write_text(json.dumps({"passive":dialect, "keeper":"modify"}))
        (root / "data/config.yml").write_text("git_source: 'http://127.0.0.1:9/'\nplugin_sources: {pyro: 'http://127.0.0.1:9/', modify: 'http://127.0.0.1:9/'}\n")
        env = {**os.environ, "HOT_REAL_WORKER": str(worker), "HOT_CAPABILITY": str(int(capability)), "PGM_LANGUAGE":"en"}
        # The replay transport is local; ignore any ambient network proxy.
        for key in tuple(env):
            if key.lower() in {"all_proxy","http_proxy","https_proxy"}: env.pop(key)
        env["NO_PROXY"] = "*"
        steps = ["-begin_task", "-apt remove passive", "-finish_task"]
        if profile=="touched": steps.insert(0,"-retired_cmd")
        events = [dict(id=i+1, chat_id=101, sender_id=101, outgoing=True, text=t) for i,t in enumerate(steps)]
        events_path = root / "events.ndjson"
        events_path.write_text("\n".join(map(json.dumps,events))+"\n")
        p = subprocess.run([app,"--root",root,"--legacy-host",shim,"replay",events_path], cwd=root, env=env,
                           text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=90)
        rows = [json.loads(r) for r in (root/"probe.jsonl").read_text().splitlines()] if (root/"probe.jsonl").exists() else []
        assert p.returncode == 0 and not (root/"plugins/passive.py").exists(), (p.stdout,p.stderr,rows)
        labels = [r[0] for r in rows]
        hot = capability and profile != "touched"
        expected = ["import","start","finish","publish"] if hot else ["import","start","pre","import","finish"]
        assert labels == expected,(dialect,capability,rows,p.stdout,p.stderr)
        indices = {r[0]:r for r in rows}
        assert (indices["start"][1]==indices["finish"][1]) is hot
        return round((indices["finish"][2]-indices["start"][2])/1_000_000,2)

def proxy():
    # Keep ordinary file/line descriptors, termination and process status. Do
    # not interpret dispatches or synthesize any successful response.
    worker = subprocess.Popen([os.environ["HOT_REAL_WORKER"],*sys.argv[1:]], stdin=sys.stdin.buffer, stdout=subprocess.PIPE)
    try:
        for line in worker.stdout:
            if os.environ["HOT_CAPABILITY"]=="0":
                frame = json.loads(line)
                if frame.get("type")=="ready":
                    frame.pop("plugin_unload_v1", None)
                    line = (json.dumps(frame)+"\n").encode()
            sys.stdout.buffer.write(line)
            sys.stdout.buffer.flush()
    finally:
        try:
            worker.wait(timeout=8)
        except subprocess.TimeoutExpired:
            worker.terminate()
            worker.wait(timeout=8)
    return worker.returncode

def main():
    if "HOT_REAL_WORKER" in os.environ:
        return proxy()
    a=argparse.ArgumentParser(description=__doc__)
    a.add_argument("app",type=Path); a.add_argument("worker",type=Path)
    a.add_argument("--profile",choices=["passive","pristine","touched"],default="passive")
    a.add_argument("--samples",type=int,default=3)
    a.add_argument("--mode",choices=["both","cold","hot"],default="both")
    opts=a.parse_args()
    assert 1<=opts.samples<=50
    results={}
    for n in range(opts.samples):
        for d in ("modify","pyro"):
            for hot in ([False, True] if n % 2 == 0 else [True, False]):
                if opts.mode=="hot" and not hot or opts.mode=="cold" and hot: continue
                label=f"{d}/{'fallback-after-use' if hot and opts.profile=='touched' else 'hot' if hot else 'cold'}"
                ms=run(opts.app.resolve(),Path(__file__).resolve(),opts.worker.resolve(),d,hot,opts.profile)
                results.setdefault(label,[]).append(ms)
                print(f"{label} #{n+1}: {ms} ms",flush=True)
    print(json.dumps({k:{"ms":v,"median_ms":statistics.median(v)} for k,v in results.items()},indent=2))
    return 0
if __name__=="__main__":
    sys.exit(main())
