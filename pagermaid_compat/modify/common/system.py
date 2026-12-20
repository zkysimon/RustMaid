"""System command helpers with the Modify event and client in scope."""

import contextlib
import io
import sys as sys  # available in the legacy eval globals
import traceback

from pagermaid.common.system import paste_pb as paste_pb
from pagermaid.utils import lang

from ..services import bot, client as httpx_client, sqlite  # noqa: F401 - public eval globals
from ..utils.listener import from_self


async def run_eval(cmd: str, message=None) -> str:
    output = io.StringIO()
    errors = io.StringIO()
    with contextlib.redirect_stdout(output), contextlib.redirect_stderr(errors):
        try:
            await aexec(cmd, message, bot)
        except Exception:
            return traceback.format_exc()
    return errors.getvalue() or output.getvalue() or "Success"


async def aexec(code, event, client):
    lines = [
        "async def __aexec(e, client):",
        " msg = message = context = e",
        " reply = await context.get_reply_message() if context else None",
        " chat = e.chat_id if e else None",
        *(" " + line for line in code.split("\n")),
    ]
    local = {}
    exec("\n".join(lines), globals(), local)
    return await local["__aexec"](event, client)


async def process_exit(start: int, _client, message=None):
    if message:
        sqlite["exit_msg"] = {"cid": message.chat_id, "mid": message.id}
        return
    data = sqlite.get("exit_msg", {})
    cid, mid = data.get("cid", 0), data.get("mid", 0)
    if start and cid and mid:
        with contextlib.suppress(Exception):
            msg = await _client.get_messages(cid, ids=mid)
            await msg.edit(
                (msg.text if from_self(msg) and msg.text else "")
                + f"\n\n> {lang('restart_complete')}"
            )
        del sqlite["exit_msg"]
