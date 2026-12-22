"""Two worker lifetimes over one synthetic instance. No SDK connects to Telegram."""
import asyncio
import inspect
from contextlib import redirect_stdout
from io import BytesIO, StringIO
from types import SimpleNamespace as NS
from unittest.mock import AsyncMock, Mock

from pyrogram import raw as pr
from pyrogram.raw.core.tl_object import TLObject
from telethon import functions, types as tt
from telethon.extensions import BinaryReader

LABEL = "PagerMaid has been restarted."
SUFFIX = "\n\n" + LABEL


def decode(data, modify):
    return BinaryReader(data).tgread_object() if modify else TLObject.read(BytesIO(data))


def units(value):
    return len(value.encode("utf-16-le")) // 2


async def exercise():
    messages = {}
    spans = {}
    dialogs = {}
    incoming_from_self = set()
    channel = -1000000000007

    def target(cid, *, input_peer=False):
        if cid == channel:
            return tt.InputPeerChannel(7, 1234) if input_peer else tt.PeerChannel(7)
        assert cid == -7
        return tt.InputPeerChat(7) if input_peer else tt.PeerChat(7)

    reads = []
    edits = []
    faults = {}
    gate = asyncio.Event()
    entered = asyncio.Event()
    owner = 42

    def client(modify):
        sdk = AsyncMock() if modify else Mock()
        sdk.me = NS(id=owner, is_self=True)

        async def fetch(cid, *args, **kw):
            if modify:
                assert not args and set(kw) == {"ids"}
                mid = kw["ids"]
            else:
                assert not kw and len(args) == 1
                mid = args[0]
            reads.append((modify, cid, mid))
            if faults.get(mid) == "hold":
                entered.set()
                await gate.wait()
            if faults.pop((mid, "read"), False):
                raise OSError("synthetic fetch failure")
            body, caption, owned = messages[mid]
            assert cid == dialogs.get(mid, -7)
            message = tt.Message(id=mid, peer_id=target(cid), date=None,
                                 message=body, out=owned and mid not in incoming_from_self,
                                 from_id=tt.PeerUser(owner if owned else 17),
                                 media=tt.MessageMediaPhoto() if caption else None, invert_media=caption,
                                 entities=[decode(data, True) for data in spans.get(mid, [])])
            return message if modify else decode(bytes(message), False)

        async def edit(request):
            # Decode both real SDK requests with the other dialect's TL schema.
            data = bytes(request) if modify else request.write()
            assert type(decode(data, not modify)).__name__ in ("EditMessage", "EditMessageRequest")
            req = decode(data, True)
            assert isinstance(req, functions.messages.EditMessageRequest)
            mid = req.id
            _, caption, owned = messages[mid]
            cid = dialogs.get(mid, -7)
            assert owned and req.peer == target(cid, input_peer=True) and req.media is None
            assert req.no_webpage and bool(req.invert_media) == caption and req.rich_message is None
            assert isinstance(req.entities[-1], tt.MessageEntityBlockquote)
            edits.append((modify, mid, req.message))
            messages[mid] = (req.message, caption, owned)
            spans[mid] = [bytes(entity) for entity in req.entities]
            if faults.pop((mid, "ack"), False):
                raise OSError("synthetic lost edit acknowledgement")
            ack_id = mid + 1 if faults.pop((mid, "wrong_ack"), False) else mid
            msg = tt.Message(id=ack_id, peer_id=target(cid), date=None, message=req.message)
            if cid == channel:
                update = tt.UpdateEditChannelMessage(msg, pts=1, pts_count=1)
                ack = tt.Updates(updates=[update], users=[], chats=[], date=None, seq=1)
            else:
                ack = tt.UpdateShort(update=tt.UpdateEditMessage(msg, pts=1, pts_count=1), date=None)
            return decode(bytes(ack), modify)

        sdk.get_messages = AsyncMock(side_effect=fetch)
        def peer(cid):
            return decode(bytes(target(cid, input_peer=True)), modify)

        if modify:
            sdk.get_input_entity = AsyncMock(side_effect=peer)
            sdk.side_effect = edit
        else:
            sdk.resolve_peer = AsyncMock(side_effect=peer)

            async def invoke(request):
                if isinstance(request, pr.functions.channels.GetMessages):
                    assert (request.channel.channel_id, request.channel.access_hash) == (7, 1234)
                    message = await fetch(channel, request.id[0].id)
                elif isinstance(request, pr.functions.messages.GetMessages):
                    message = await fetch(-7, request.id[0].id)
                else:
                    return await edit(request)
                return pr.types.messages.Messages(messages=[message], topics=[], chats=[],
                                                  users=[pr.types.User(id=owner, is_self=True)])

            sdk.invoke = AsyncMock(side_effect=invoke)
        return sdk

    def create():
        shared = {}
        bridge = NS(pyro=client(False), modify=client(True), wire=Mock())
        bridge.wire.framework = AsyncMock(return_value={"handled": True})
        # Modify-first also checks the startup provider when both SDKs get installed.
        modify = views(root, bridge, "modify", shared)
        pyro = views(root, bridge, "pyro", shared)
        return shared, bridge, pyro, modify

    async def close(shared):
        if shared["scheduler"].running:
            shared["scheduler"].shutdown(wait=False)
            await asyncio.sleep(0)
        shared["sqlite"].close()
        await shared["client"].aclose()

    shared, bridge, pyro, modify = create()
    for modules, sdk in ((pyro, bridge.pyro), (modify, bridge.modify)):
        assert await modules["pagermaid.modules.system"].restart_startup_hook(client=sdk) is None
    for modules, sdk, tele in ((pyro, bridge.pyro, False), (modify, bridge.modify, True)):
        system = modules["pagermaid.modules.system"]
        common = modules["pagermaid.common.system"]
        assert common is modules["pagermaid.common"].system
        assert system is modules["pagermaid.modules"].system
        assert system.process_exit is common.process_exit
        assert system.run_eval is common.run_eval
        assert str(inspect.signature(common.run_eval)) == "(cmd: str, message=None) -> str"
        assert str(inspect.signature(common.aexec)) == "(code, event, client)"
        assert inspect.iscoroutinefunction(common.run_eval) and inspect.iscoroutinefunction(common.aexec)
        opaque = object()
        assert await common.run_eval(cmd="print((10 - 2) / 4)", message=opaque) == "2.0\n"
        class SDKText(str):
            def __len__(self):
                raise AssertionError("invoked an input hook")

            def __str__(self):
                raise AssertionError("coerced an SDK string")

        assert await common.run_eval(SDKText("print(8)")) == "8\n"
        assert (await common.run_eval(SDKText("测" * 512))).startswith("ValueError: ")
        assert await common.run_eval("return 35") == "Success"
        assert await common.aexec(code="return 6 * 7", event=opaque, client=opaque) == 42
        assert await common.aexec("return False", opaque, opaque) is False
        assert await common.aexec("6 * 7", opaque, opaque) is None
        reason = await common.run_eval("print(message.chat)")
        assert reason.startswith("PermissionError: ") and "message.chat" not in reason
        try:
            await common.aexec("return client.get_me()", opaque, opaque)
        except PermissionError:
            pass
        else:
            raise AssertionError("a client method was accepted")
        with redirect_stdout(StringIO()) as other_plugin:
            assert await common.run_eval("print('private')") == "private\n"
            try:
                await common.aexec("print('private')", opaque, opaque)
            except PermissionError:
                pass
            else:
                raise AssertionError("diagnostic accepted a shared output sink")
            assert other_plugin.getvalue() == ""
        if hasattr(common, "paste_pb"):
            assert system.paste_pb is common.paste_pb
        for func, params in (
            (common.process_exit, "(start, _client, message=None)"),
            (system.restart_startup_hook, "(client)"),
            (system.restart_shutdown_hook, "(client, message)"),
            (system.restart, "(message)"), (system.send_log, "(message)"),
            (system.sh, "(message)"), (system.sh_eval, "(message)"),
        ):
            signature = inspect.signature(func)
            erased = signature.replace(parameters=[
                p.replace(annotation=inspect.Parameter.empty) for p in signature.parameters.values()
            ])
            assert inspect.iscoroutinefunction(func) and str(erased) == params
        assert inspect.signature(common.process_exit).parameters["start"].annotation is int
        assert inspect.signature(system.restart).parameters["message"].annotation == "Message"
        assert inspect.signature(system.restart_shutdown_hook).parameters["client"].annotation == "Client"
        assert await common.process_exit(0, sdk) is None
        assert await system.restart_shutdown_hook(sdk, None) is None
        msg = NS(id=2 if tele else 1, chat_id=-7, chat=NS(id=-7), text=",restart")
        # A plugin-supplied message cannot select a command body, sender or destination.
        await system.sh(message=opaque)
        bridge.wire.framework.assert_awaited_with("command", "sh", {"arguments": ""})
        await system.sh_eval.handler(*([opaque] if tele else [sdk, opaque]))
        bridge.wire.framework.assert_awaited_with("command", "eval", {"arguments": ""})
        await system.restart(message=msg)
        bridge.wire.framework.assert_awaited_with("command", "restart", {"arguments": ""})
        await system.send_log.handler(*([msg] if tele else [sdk, msg]))
        bridge.wire.framework.assert_awaited_with("command", "send_log", {"arguments": ""})
        await system.restart_shutdown_hook(client=sdk, message=msg)
        assert shared["sqlite"]["exit_msg"] == {"cid": -7, "mid": msg.id}
    assert reads == edits == []
    assert len(shared["hook_functions"]["startup"] & {pyro["pagermaid.modules.system"].restart_startup_hook,
                                                      modify["pagermaid.modules.system"].restart_startup_hook}) == 1
    # Pre-migration record: no account field. It must survive alongside new requests.
    shared["sqlite"]["exit_msg"] = {"cid": -7, "mid": 3}
    await close(shared)

    shared, bridge, pyro, modify = create()
    system = modify["pagermaid.modules.system"]
    messages.update({1: ("caption", True, True), 2: ("text", False, True), 3: ("original", False, True)})
    faults[(1, "read")] = True
    faults[(2, "ack")] = True
    shared["scheduler"].start()
    await system.restart_startup_hook(bridge.modify)
    retry = shared["scheduler"].get_job("system.restart_receipts")
    assert retry.func is system.process_exit and retry.args == (True, bridge.modify)
    assert [mid for _, mid, _ in edits] == [2, 3]
    # A different account cannot consume the two scoped pending receipts.
    bridge.modify.me.id = 99
    before = len(reads)
    await system.restart_startup_hook(bridge.modify)
    assert len(reads) == before
    bridge.modify.me.id = owner
    faults[1] = "hold"
    before = len(reads)
    task = asyncio.create_task(system.restart_startup_hook(bridge.modify))
    await asyncio.wait_for(entered.wait(), timeout=2)
    assert reads[before:] == [(True, -7, 1)]
    task.cancel()
    try:
        await task
    except asyncio.CancelledError:
        pass
    else:
        raise AssertionError("cancellation was swallowed")
    assert shared["scheduler"].get_job("system.restart_receipts") is not None
    del faults[1]
    await close(shared)

    shared, bridge, pyro, modify = create()
    system = pyro["pagermaid.modules.system"]
    # Drive the actual registered startup hook, concurrently with a direct call.
    await asyncio.gather(pyro["pagermaid.hook"].HookRunner.startup(), system.restart_startup_hook(bridge.pyro))
    writes = [call for call in bridge.pyro.invoke.await_args_list
              if isinstance(call.args[0], pr.functions.messages.EditMessage)]
    assert len(writes) == 1
    assert messages == {1: ("caption" + SUFFIX, True, True), 2: ("text" + SUFFIX, False, True),
                        3: ("original" + SUFFIX, False, True)}
    assert [mid for _, mid, _ in edits] == [2, 3, 1]
    assert "exit_msg" not in shared["sqlite"]
    before = list(reads)
    await system.process_exit(1, bridge.pyro)
    assert before == reads
    # Shutdown after the SDK was disconnected must persist without an identity RPC.
    bridge.pyro.me = None
    await system.process_exit(False, None, NS(id=4, chat=NS(id=-7), outgoing=True,
                                              from_user=NS(id=42, is_self=True)))
    assert shared["sqlite"]["exit_msg"] == {"cid": -7, "mid": 4}
    bridge.pyro.get_me.assert_not_called()
    messages[4] = ("not the owner", False, False)
    bridge.pyro.me = NS(id=owner)
    await system.process_exit(True, bridge.pyro)
    assert shared["sqlite"]["exit_msg"] == {"cid": -7, "mid": 4}
    assert messages[4] == ("not the owner", False, False)
    messages[4] = ("queued offline", False, True)
    faults[(4, "wrong_ack")] = True
    await system.process_exit(True, bridge.pyro)
    assert messages[4] == ("queued offline" + SUFFIX, False, True)
    assert shared["sqlite"]["exit_msg"] == {"cid": -7, "mid": 4}
    await system.process_exit(True, bridge.pyro)
    assert "exit_msg" not in shared["sqlite"]

    # The two SDKs read the same TL body and caption entities; there is no
    # parser between a literal Markdown/HTML string and messages.editMessage.
    for tele, modules, sdk in ((True, modify, bridge.modify), (False, pyro, bridge.pyro)):
        system = modules["pagermaid.modules.system"]
        for caption in (False, True):
            mid = 10 + 2 * int(tele) + int(caption)
            cid = dialogs[mid] = channel if caption else -7
            if not tele and not caption:
                incoming_from_self.add(mid)
            capacity = (1024 if caption else 4096) - units(SUFFIX)
            prefix = "😀 **<b>" + "x" * (capacity - units("😀 **<b>") - 1)
            body = prefix + "😀z"
            messages[mid] = (body, caption, True)
            emoji = tt.MessageEntityCustomEmoji(0, 2, 123456)
            mention = tt.MessageEntityMentionName(3, 2, 17)
            diff = tt.MessageEntityDiffInsert(6, 1)
            spans[mid] = [bytes(emoji), bytes(mention), bytes(tt.MessageEntityUnderline(5, units(body) - 5)),
                          bytes(diff), bytes(tt.MessageEntityCustomEmoji(units(prefix), 2, 765))]
            shared["sqlite"]["exit_msg"] = {"cid": cid, "mid": mid}
            faults[(mid, "ack")] = True
            before = len(edits)
            await system.process_exit(True, sdk)
            assert shared["sqlite"]["exit_msg"] == {"cid": cid, "mid": mid}
            assert messages[mid] == (prefix + SUFFIX, caption, True)
            assert spans[mid] == [
                bytes(emoji),
                bytes(tt.InputMessageEntityMentionName(3, 2, tt.InputUserFromMessage(target(cid, input_peer=True), mid, 17))),
                bytes(tt.MessageEntityUnderline(5, units(prefix) - 5)), bytes(diff),
                bytes(tt.MessageEntityBlockquote(units(prefix) + 2, units(LABEL))),
            ]
            await system.process_exit(True, sdk)
            assert len(edits) == before + 1 and "exit_msg" not in shared["sqlite"]

        messages[20] = ("old receipt\n\n> " + LABEL, False, True)
        shared["sqlite"]["exit_msg"] = {"cid": -7, "mid": 20}
        before = len(edits)
        await system.process_exit(True, sdk)
        assert len(edits) == before and "exit_msg" not in shared["sqlite"]

        # A substitute SDK or a resolved peer for another conversation cannot
        # consume even a valid historical marker or reach get_messages/edit.
        mid = 30 + int(tele)
        messages[mid] = ("pending", False, True)
        marker = {"cid": -7, "mid": mid}
        shared["sqlite"]["exit_msg"] = marker
        before = len(reads), len(edits)
        try:
            await system.process_exit(True, Mock())
        except PermissionError:
            pass
        else:
            raise AssertionError("unmanaged client was allowed to deliver a receipt")
        resolver = sdk.get_input_entity if tele else sdk.resolve_peer
        original_resolver = resolver.side_effect
        resolver.side_effect = lambda _: decode(bytes(tt.InputPeerChat(8)), tele)
        try:
            await system.process_exit(True, sdk)
        finally:
            resolver.side_effect = original_resolver
        assert (len(reads), len(edits)) == before and shared["sqlite"]["exit_msg"] == marker
        await system.process_exit(True, sdk)
        assert messages[mid] == ("pending" + SUFFIX, False, True)
        assert "exit_msg" not in shared["sqlite"]
    await close(shared)


loop = asyncio.new_event_loop()
asyncio.set_event_loop(loop)
try:
    loop.run_until_complete(exercise())
finally:
    loop.close()
    asyncio.set_event_loop(None)
