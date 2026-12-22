"""Exercise the scoped exports with independently constructed, offline SDK clients."""
import inspect
from unittest import TestCase
from unittest.mock import patch

from pagermaid.services import bot
from pagermaid.version import pgm_pyrogram

if pgm_pyrogram:
    from pyrogram import Client as native
    from pyrogram.client import Client as canonical
    from pyromod.listen import Client as package
    from pyromod.listen.listen import Client as leaf, Dispatcher
    from pyrogram.dispatcher import Dispatcher as sdk_dispatcher
else:
    from telethon import TelegramClient as native
    from telethon.client.telegramclient import TelegramClient as canonical
    from telethon.sessions import MemorySession
    from pyromod.listen import TelegramClient as package
    from pyromod.listen.listen import TelegramClient as leaf
    from pyromod.listen.listen import HandlerList as listen_handler_list
    from pyromod.utils import handler_priority
    from pyromod.utils.handler_priority import HandlerList


def bare_signature(function):
    signature = inspect.signature(function)
    parameters = [p.replace(annotation=p.empty) for p in signature.parameters.values()]
    return str(signature.replace(parameters=parameters, return_annotation=signature.empty))


check = TestCase()
assert native is canonical
assert package is leaf and leaf.__bases__ == (native,)
assert leaf.__module__ == "pyromod.listen.listen" and native.__module__ != leaf.__module__
assert leaf.__dict__["__init__"] is native.__init__
assert leaf.__init__.patchable is True
assert bare_signature(leaf) == bare_signature(native) == "(*args, **kwargs)"
assert bare_signature(leaf.__init__) == "(self, *args, **kwargs)"
assert isinstance(bot, native) and not isinstance(bot, leaf)
for cls in (native, leaf):
    with check.assertRaises(TypeError):
        cls(_unknown_sdk_option=True)

result = {
    "package_is_leaf": package is leaf,
    "direct_native_base": leaf.__bases__ == (canonical,),
    "class": f"{leaf.__module__}.{leaf.__qualname__}",
    "native": f"{native.__module__}.{native.__qualname__}",
    "constructor": bare_signature(leaf),
    "sdk_constructor": bare_signature(native),
    "sdk_original": bare_signature(native.old__init__),
    "bot_original": bare_signature(bot.old__init__),
}
if pgm_pyrogram:
    assert Dispatcher.__bases__ == (sdk_dispatcher,)
    assert Dispatcher.__dict__["add_handler"] is sdk_dispatcher.add_handler
    assert Dispatcher.add_handler.patchable is True
    assert bare_signature(Dispatcher.add_handler) == "(self, handler, group, first=False)"
    assert bare_signature(Dispatcher.oldadd_handler) == "(self, handler, group)"
    client = leaf("listen-probe", api_id=1, api_hash="offline", in_memory=True,
                  no_updates=True, fetch_topics=False)
    assert type(client) is leaf and client.using_mod and client.listening == {}
    dispatcher = client.dispatcher
    assert type(dispatcher) is sdk_dispatcher
    assert bare_signature(dispatcher.add_handler) == "(handler, group, first=False)"
    with check.assertRaises(TypeError):
        dispatcher.add_handler(object())
    with check.assertRaises(TypeError):
        dispatcher.add_handler(object(), 12, unexpected=True)
    with check.assertRaises(TypeError):
        dispatcher.add_handler(object(), 12, group=12)
    assert dispatcher.add_handler("tail", 12) is None
    saved = dispatcher.groups
    assert Dispatcher.add_handler(self=dispatcher, handler="front", group=12, first=True) is None
    assert saved[12] == ["tail"] and dispatcher.groups[12] == ["front", "tail"]
    assert dispatcher.add_handler("new-front", 12, 1) is None
    assert dispatcher.add_handler("earlier group", -3, first=True) is None
    assert list(dispatcher.groups) == sorted(dispatcher.groups)
    with check.assertRaises(TypeError):
        dispatcher.add_handler("invalid", "unorderable", first=True)
    assert "unorderable" not in dispatcher.groups and not dispatcher._groups_lock.locked()
    with patch.object(dispatcher, "oldadd_handler", return_value=object()) as original:
        assert dispatcher.add_handler("delegated", 12, first=[]) is original.return_value
        original.assert_called_once_with("delegated", 12)
    result.update(dispatcher=bare_signature(Dispatcher.add_handler), group=dispatcher.groups[12],
                  previous_group=saved[12], device_model=client.device_model,
                  system_version=client.system_version)
else:
    session = MemorySession()
    client = leaf(session, api_id=1, api_hash="offline")
    assert type(client) is leaf and client.session is session
    assert type(client._event_builders) is HandlerList is handler_priority.HandlerList is listen_handler_list
    assert bare_signature(HandlerList.append) == "(self, _HandlerList__object)"

    async def normal(event):
        pass

    async def urgent(event):
        pass

    async def also_urgent(event):
        pass

    urgent._priority = also_urgent._priority = 2
    for callback in (normal, urgent, also_urgent):
        client.add_event_handler(callback)
    order = [callback.__name__ for _, callback in client._event_builders]
    assert order == ["urgent", "also_urgent", "normal"], order
    assert client.remove_event_handler(urgent) == 1
    result.update(handlers=type(client._event_builders).__name__, callback_order=order)

bot.sdk_listen_evidence = result
