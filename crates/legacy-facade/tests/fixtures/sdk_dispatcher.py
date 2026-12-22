"""A plugin that registers actual SDK handlers through the worker's normal import path."""
import inspect
from pathlib import Path
from unittest import TestCase

from pagermaid import bot
from pyrogram import ContinuePropagation
from pyrogram.handlers import MessageHandler
from pyromod.listen.listen import Dispatcher


def handler(label):
    async def callback(client, message):
        if message.text == "sdk dispatch":
            with Path("dispatcher-calls.txt").open("a", encoding="utf-8") as out:
                print(label, file=out)
        raise ContinuePropagation
    return MessageHandler(callback)


group = 7412
view = bot.dispatcher
assert str(inspect.signature(view.add_handler)) == "(handler, group: int, first: bool = False)"
assert view.add_handler.__annotations__ == {"group": int, "first": bool}
assert view.add_handler(handler("lower"), group - 1) is None
tail, front, pos, appended = (handler(label) for label in ("tail", "front", "positional", "bot"))
assert view.add_handler(tail, group) is None
saved = view.groups
assert view.add_handler(handler=front, group=group, first=True) is None
assert Dispatcher.add_handler(view, pos, group, True) is None
assert bot.add_handler(appended, group=group) == (appended, group)
assert saved[group] == [tail]
assert view.groups[group] == [pos, front, tail, appended]
assert list(view.groups) == sorted(view.groups)
with TestCase().assertRaises(TypeError):
    view.add_handler(handler("invalid"))
with TestCase().assertRaises(TypeError):
    view.add_handler(tail, group, first=True, unexpected=True)
bot.sdk_registration_view = view
