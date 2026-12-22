import asyncio
import sys
from pathlib import Path
from unittest import TestCase

from pagermaid.listener import listener
from pagermaid.version import pgm_telethon
from pagermaid.web import Config, web

# The managed worker never binds, connects or spawns a Web process.
def offline(event, args):
    if event in {"socket.bind", "socket.connect", "socket.sendto", "subprocess.Popen", "os.system"}:
        raise AssertionError(f"worker attempted {event}")


@web.app.get("/worker-only")
async def worker_only():
    return True


async def wait_for_file(name):
    while not Path(name).exists():
        await asyncio.sleep(0.01)


auditing = False


dialect = "modify" if pgm_telethon else "pyro"


@listener(command=f"web_probe_{dialect}")
async def probe(message):
    global auditing
    if not auditing:
        sys.addaudithook(offline)
        auditing = True
    check = TestCase()
    # Only the Rust process can select the bind, key and origin policy.
    assert Config.WEB_ENABLE
    Config.WEB_HOST = "127.0.0.2"
    Config.WEB_PORT = 1
    Config.WEB_SECRET_KEY = "worker-private-value"
    Config.WEB_ORIGINS = ["https://foreign.invalid"]
    operation = message.parameter[0]
    if operation == "start":
        assert await asyncio.gather(web.start(), web.start()) == [None, None]
    elif operation == "stop":
        assert web.stop() is None and web.shutdown_event.is_set()
        assert web.stop() is None
    elif operation == "occupied":
        with check.assertRaisesRegex(RuntimeError, "bind the configured Web listener"):
            await web.start()
    elif operation == "restricted":
        web.stop()
        with check.assertRaisesRegex(RuntimeError, "private key of at least 32 bytes"):
            await web.start()
    elif operation == "stale":
        Path("old-ready").touch()
        await wait_for_file("new-ready")
        with check.assertRaisesRegex(RuntimeError, "current managed worker"):
            web.stop()
    elif operation == "unscoped":
        import contextvars
        # An ASGI request or a background task without the owner's active callback.
        with check.assertRaises(PermissionError):
            contextvars.Context().run(web.stop)
    else:
        raise AssertionError(operation)
    Path(f"done-{message.id}").write_text(dialect, encoding="utf8")
