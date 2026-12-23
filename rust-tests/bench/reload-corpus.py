#!/usr/bin/env python3
"""Optional offline -reload test with four pinned, already-reviewed Modify commands.

Pass APP WORKER CORPUS_DIR (unpacked zkysimon/pgm_plugins at ad8a64c).
No files are fetched and no command from a tested plugin is invoked.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

PINS = {
    "atadmin": "fcf99251c148375dce202a18b337f0a0fa2f36f3de41b6824bd9ff69ffbb0aa6",
    "dd": "fe077c01cb069ca5453364af6f35c882ce42082f2917e311b58d68bb0219710d",
    "getdel": "1927b62d3415a65e187dbd83a80d4372ab6c70c33cd220ac2f7f502d34563330",
    "info": "f92d2524fd9d68424808d1999d1fea5f2e1e28372c94abdd2cb61dcdeb792af9",
}
KEEPER = """import os
from pathlib import Path
from pagermaid.listener import listener

@listener(command="markpid")
async def stamp(message):
    with open("marks", "a") as f:
        print(os.getpid(), file=f)
"""


def check(app, worker, corpus):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        plugins = root / "plugins"
        plugins.mkdir()
        data = root / "data"
        data.mkdir()
        for name, digest in PINS.items():
            contents = (corpus / name / "main.py").read_bytes()
            if hashlib.sha256(contents).hexdigest() != digest:
                raise ValueError(f"refusing unreviewed contents: {name}")
            (plugins / f"{name}.py").write_bytes(contents)
        (plugins / "keep.py").write_text(KEEPER)
        (data / "plugin_dialects.json").write_text(json.dumps(dict.fromkeys([*PINS, "keep"], "modify")))
        (data / "config.yml").write_text("git_source: 'http://127.0.0.1:9/'\n")
        commands = ["-markpid"]
        for name in PINS:
            commands.extend(("-reload " + name, "-markpid"))
        events = root / "input.ndjson"
        events.write_text("".join(json.dumps(dict(id=i, chat_id=101, sender_id=101,
                                                  outgoing=True, text=cmd)) + "\n"
                                  for i, cmd in enumerate(commands, 1)))
        env = {k: v for k, v in os.environ.items() if k.lower() not in {"all_proxy","https_proxy","http_proxy"}}
        env.update(NO_PROXY="*", PGM_LANGUAGE="en")
        proc = subprocess.run([app, "--root", root, "--legacy-host", worker, "replay", events],
                              cwd=root, env=env, capture_output=True, text=True, timeout=90)
        if proc.returncode:
            raise RuntimeError(proc.stderr)
        marks = (root / "marks").read_text().splitlines()
        frames = [json.loads(row)["action"] for row in proc.stdout.splitlines()]
        assert len(marks) == len(PINS) + 1 and len(frames) == len(PINS), (marks, frames, proc.stderr)
        for i, (name, frame) in enumerate(zip(PINS, frames)):
            assert frame["op"] == "edit" and name in frame.get("text", ""), frame
            assert "reloaded" in frame["text"].lower(), frame
            assert marks[i] == marks[i + 1], (name, marks, frame)
            print(f"{name}: targeted reload acknowledged; same worker PID; plugin command not invoked")


if __name__ == "__main__":
    check(*(Path(p).resolve() for p in sys.argv[1:]))
