"""Observe real SDK-generated requests without a Telegram connection."""
import asyncio
from contextlib import ExitStack
from unittest.mock import AsyncMock, patch
from pagermaid import bot, _bridge
from pyrogram import StopPropagation, enums, raw, types
from telethon.tl import types as mt


class Captured(Exception):
    pass


async def sent(req, **kwargs):
    raise Captured(req)


async def called(sender, req, **kwargs):
    raise Captured(req)


async def expect(call, text, entities):
    try:
        await call
    except Captured as stop:
        req = stop.args[0]
        got = [(type(e).__name__, e.offset, e.length) for e in req.entities or []]
        assert (req.message, got) == (text, entities), (req.message, got, text, entities)
        return req
    raise AssertionError("no outgoing RPC")


@bot.on_message()
async def check(pyro, event):
    modify = _bridge.modify
    addr = mt.InputPeerChat(123)
    md = "😀 **粗** <KEY>"
    html = "😀 <b>粗</b> **原** <KEY>"
    ent = [("MessageEntityBold", 3, 1)]
    plain = "😀 粗 <KEY>"
    styled = "😀 粗 **原** <KEY>"
    with ExitStack() as st:
        st.enter_context(patch.object(pyro, "resolve_peer", AsyncMock(return_value=raw.types.InputPeerChat(chat_id=123))))
        st.enter_context(patch.object(pyro, "invoke", sent))
        st.enter_context(patch.object(modify, "_call", called))
        await expect(pyro.send_message(-123, md), plain, ent)
        await expect(modify.send_message(addr, md), plain, ent)
        await expect(pyro.edit_message_text(-123, 7, html), styled, ent)
        await expect(modify.edit_message(addr, 7, html), styled, ent)
        reply = await expect(event.reply_text(html), styled, ent)
        assert reply.reply_to.reply_to_msg_id == event.id
        doc = mt.InputMediaDocument(mt.InputDocument(2, 3, b""))
        await expect(modify.send_file(addr, doc, caption=html), styled, ent)
        await expect(pyro.edit_message_caption(-123, 7, caption=md), plain, ent)
        for fn, markdown, disabled in [(lambda s, **kw: pyro.send_message(-123, s, **kw), enums.ParseMode.MARKDOWN, enums.ParseMode.DISABLED),
                                       (lambda s, **kw: modify.send_message(addr, s, **kw), "md", None)]:
            await expect(fn("<b>误判 **粗**"), "<b>误判 粗", [("MessageEntityBold", 6, 1)])
            await expect(fn("`<b>x</b>`"), "<b>x</b>", [("MessageEntityCode", 0, 8)])
            await expect(fn("<i>字</i>", parse_mode=markdown), "<i>字</i>", [])
            await expect(fn("**字**", parse_mode=disabled), "**字**", [])
        pe = types.MessageEntity(type=enums.MessageEntityType.ITALIC, offset=0, length=2)
        te = mt.MessageEntityItalic(0, 2)
        await expect(pyro.send_message(-123, html, entities=[pe]), html, [("MessageEntityItalic", 0, 2)])
        await expect(pyro.edit_message_text(-123, 7, html, None, [pe]), html, [("MessageEntityItalic", 0, 2)])
        await expect(pyro.edit_message_caption(-123, 7, caption=html, caption_entities=[pe]), html, [("MessageEntityItalic", 0, 2)])
        await expect(modify.send_message(addr, html, formatting_entities=[te]), html, [("MessageEntityItalic", 0, 2)])
        await expect(modify.send_message(addr, html, formatting_entities=[]), html, [])
        # No mutable "next parse" state: an overlapping plain edit must not inherit entities.
        await asyncio.gather(
            expect(pyro.edit_message_text(-123, 8, html, entities=[pe]), html, [("MessageEntityItalic", 0, 2)]),
            expect(pyro.edit_message_text(-123, 9, html), styled, ent),
        )
        pyro.set_parse_mode(enums.ParseMode.DISABLED)
        modify.parse_mode = None
        await expect(pyro.send_message(-123, md), md, [])
        await expect(modify.send_message(addr, md), md, [])
    raise StopPropagation
