"""Deliver the two reviewed offline commands through one production update worker."""

from pathlib import Path
from unittest.mock import patch

from offline import OWNER, PEER, Stream, Telegram


async def exercise(primary, bridge):
    import _pagermaid_native
    from pyrogram import raw, types
    from pyrogram.storage import SQLiteStorage
    from telethon import events

    from pagermaid.listener import _lock
    from pagermaid.static import read_context
    from pagermaid_compat import dispatcher

    telegram = Telegram()
    telegram.users[0].premium = True
    telegram.users[0].emoji_status = raw.types.EmojiStatus(
        document_id=17, until=1704067200
    )
    stream = Stream(primary, telegram, _pagermaid_native, dispatcher.dispatch_packet)
    delivered = []
    self_requests = []

    async def rpc(query, *args, **kwargs):
        event = dispatcher.current_event()
        if isinstance(event, types.Message) and event._client is primary:
            dialect = "pyro"
        elif isinstance(event, events.NewMessage.Event) and event.client is bridge:
            dialect = "modify"
        else:
            raise AssertionError(f"Wrong native event in primary RPC: {type(event)}")
        if read_context.get((PEER, event.id)) is not True or _lock.locked():
            raise AssertionError("Callback did not own the shared dispatch claim")
        delivered.append(dialect)
        if isinstance(query, raw.functions.users.GetUsers):
            assert len(query.id) == 1 and isinstance(
                query.id[0], raw.types.InputUserSelf
            )
            self_requests.append(query)
            return [telegram.users[0]]
        return await telegram.invoke(query, *args, **kwargs)

    # Use the SDK's in-memory SQLite peer cache. No authorization or Telegram session is opened.
    primary.storage = SQLiteStorage("catalog", workdir=Path.cwd(), in_memory=True)
    await primary.storage.open()
    try:
        await primary.storage.user_id(OWNER)
        await primary.storage.is_bot(False)
        primary.is_connected = True  # SDK peer lookups use the seeded cache.
        primary.workers = 1
        primary.skip_updates = True
        with (
            patch.object(primary, "invoke", rpc),
            patch.object(dispatcher, "dispatch_packet", stream.observed),
        ):
            await primary.dispatcher.start()
            try:
                status = await stream.send(",get_status")
                links = await stream.send("-hl https://example.invalid/catalog")
            finally:
                await primary.dispatcher.stop()
    finally:
        primary.is_connected = False
        await primary.storage.close()

    assert stream.calls == {1: 1, 2: 1} and not read_context, (
        "Packet or claim counts differ"
    )
    assert delivered == ["pyro", "pyro", "modify", "modify"], delivered
    assert len(self_requests) == 1 and not telegram.unexpected
    assert len(status) == 1 and len(links) == 2, (status, links)
    assert all(
        isinstance(q, raw.functions.messages.EditMessage) and q.peer.user_id == PEER
        for q in (*status, *links)
    )
    assert [q.id for q in (*status, *links)] == [1, 2, 2]
    expected = "你的自定义 emoji 状态是 🔥 （有效期至：2024-01-01 08:00:00）"
    assert status[0].message == expected, repr(status[0].message)
    (emoji,) = status[0].entities
    assert (
        isinstance(emoji, raw.types.MessageEntityCustomEmoji)
        and emoji.document_id == 17
    )
    assert [q.message for q in links] == ["正在生成 . . .", "\u3164" * 7], [
        q.message for q in links
    ]
    (link,) = links[1].entities
    assert (
        isinstance(link, raw.types.MessageEntityTextUrl)
        and link.url == "https://example.invalid/catalog"
    )
    assert links[1].no_webpage is True, "Hyperlink requested a web preview"
    return {
        "get_status": {
            "command": ",get_status",
            "edit": status[0].message,
            "custom_emoji_id": emoji.document_id,
        },
        "hyperlink": {
            "command": "-hl",
            "edits": [q.message for q in links],
            "url": link.url,
            "no_preview": links[1].no_webpage,
        },
        "primary_rpc_dialects": delivered,
        "packets": len(stream.calls),
    }
