#!/usr/bin/env python3
"""Real offline Telegram replay: late-owned Telethon listener/timer requires cold retirement."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

TARGET = '''
import asyncio, os
from pathlib import Path
from pagermaid.listener import listener
from telethon import events

@listener(command="arm_probe")
async def arm(message):
    async def stale(_):
        Path("stale-raw").touch()
    message.client.add_event_handler(stale, events.MessageEdited(incoming=True))
    async def wait():
        while not Path("after-cutover").is_file():
            await asyncio.sleep(.005)
        Path("stale-task").touch()
    asyncio.create_task(wait())
    Path("armed").write_text(str(os.getpid()))
'''
KEEP = '''
import asyncio, os
from pathlib import Path
from pagermaid.listener import listener
from pagermaid.hook import Hook

@Hook.reload_preprocessor()
async def before():
    with open("pre", "a") as f:
        print(os.getpid(), file=f)

@listener(command="post_probe")
async def post(message):
    Path("after-cutover").write_text(str(os.getpid()))
    await asyncio.sleep(.15)
'''

def main(app, host):
    with tempfile.TemporaryDirectory() as d:
        root=Path(d)
        (root/"data").mkdir()
        (root/"plugins").mkdir()
        (root/"plugins/armprobe.py").write_text(TARGET)
        (root/"plugins/keeper.py").write_text(KEEP)
        (root/"data/config.yml").write_text("git_source: 'http://127.0.0.1:9/'\nplugin_sources: {pyro: 'http://127.0.0.1:9/', modify: 'http://127.0.0.1:9/'}\n")
        (root/"data/plugin_dialects.json").write_text('{"armprobe":"modify","keeper":"modify"}')
        events=[dict(id=i,chat_id=101,sender_id=101,outgoing=True,text=cmd) for i,cmd in
                enumerate(["-arm_probe","-apt remove armprobe","-post_probe"],1)]
        events.append(dict(kind="edited",id=4,chat_id=101,sender_id=202,outgoing=False,text="synthetic edit"))
        path=root/"events"
        path.write_text("\n".join(map(json.dumps,events))+"\n")
        env={k:v for k,v in os.environ.items() if k.lower() not in {"all_proxy","http_proxy","https_proxy"}}
        env.update(NO_PROXY="*",PGM_LANGUAGE="en")
        p=subprocess.run([app,"--root",root,"--legacy-host",host,"replay",path],
                         cwd=root,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,timeout=45)
        assert p.returncode==0,(p.stdout,p.stderr)
        assert not (root/"plugins/armprobe.py").exists(),(p.stdout,p.stderr)
        old=(root/"armed").read_text()
        assert (root/"after-cutover").read_text()!=old
        assert (root/"pre").read_text().splitlines()==[old]
        assert not (root/"stale-task").exists()
        assert not (root/"stale-raw").exists()
        print("late Telethon handler and pending task: conservative full fallback; no stale action")
if __name__=="__main__":
    main(*(Path(a).resolve() for a in sys.argv[1:]))
