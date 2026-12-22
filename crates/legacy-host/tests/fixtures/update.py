"""Exercise historical call sites on the real worker loop with a fake parent."""
import inspect
import sys
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import AsyncMock, patch

from pagermaid import bot, pgm_pyrogram, static
from pagermaid.common import update as common
from pagermaid.common.update import update
from pagermaid.enums import Message
from pagermaid.enums.command import CommandHandler
from pagermaid.listener import listener
from pagermaid.modules import update as commands
from pagermaid.modules.update import update_function

assert inspect.ismodule(common) and inspect.ismodule(commands)
if hasattr(static, "_probe_common_update"):
    assert common is static._probe_common_update
else:
    static._probe_common_update = common
assert common.update is update is update_function is commands.update_function
assert inspect.isfunction(update) and inspect.iscoroutinefunction(update)
assert str(inspect.signature(update)) == "(force: bool = False)"
command = commands.update
assert isinstance(command, CommandHandler) and command._pgp_command__ == "update"
assert inspect.iscoroutinefunction(command.func())
parameters = inspect.signature(command.func()).parameters
assert tuple(parameters) == ("message",) and parameters["message"].annotation is Message


def offline(event, _args):
    if event in {"os.exec", "os.spawn", "os.system", "subprocess.Popen",
                 "socket.connect", "socket.getaddrinfo"}:
        raise AssertionError(f"unexpected worker operation {event}")


@listener(pattern=r"^(-)update(?: |$)(.*)", incoming=True, outgoing=True, ignore_edited=True)
async def probe(message):
    if message.id == 1:
        sys.addaudithook(offline)
        assert message.parameter == []
        assert await update() is None
        assert await command(message=message) is None
        with patch.object(commands, "update_function", AsyncMock(return_value=object())) as helper:
            assert await command(message) is None
            helper.assert_awaited_once_with(False)
        with patch.object(commands, "update_function", lambda force: None):
            with TestCase().assertRaises(TypeError):
                await command(message)
    elif message.id == 2:
        assert message.parameter == ["debug"]
        assert await update_function(True) is None
        assert await update(force=True) is None
        if pgm_pyrogram:
            assert await command.handler(bot, message) is None
        else:
            assert await command.handler(message) is None
    elif message.id == 3:
        with TestCase().assertRaises(TypeError):
            await update(source="caller-controlled")
        with TestCase().assertRaisesRegex(PermissionError, "active parent dispatch"):
            await update()
    elif message.id == 4:
        # A plugin can edit its SDK message. Only the parent holds the original.
        message.parameter = ["changed locally"]
        with TestCase().assertRaisesRegex(RuntimeError, "force differs from original"):
            await command(message)
    elif message.id in (5, 6):
        # A second space creates two empty fields in both historical listeners.
        assert message.parameter == (["", ""] if message.id == 5 else [])
        assert await command(message) is None
    else:
        fabricated = SimpleNamespace(outgoing=True, sender_id=42, parameter=[])
        with TestCase().assertRaisesRegex(RuntimeError, "update requires owner"):
            await command(message=fabricated)
