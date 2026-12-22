"""Two worker lifetimes over one synthetic instance. No SDK connects to Telegram."""
import asyncio
import inspect
from contextlib import redirect_stdout
from io import StringIO
from types import SimpleNamespace as NS
from unittest.mock import AsyncMock, Mock

SUFFIX = "\n\n> PagerMaid has been restarted."


async def exercise():
    messages = {}
    reads = []
    edits = []
    faults = {}
    gate = asyncio.Event()
    entered = asyncio.Event()
    owner = 42

    def client(modify):
        sdk = Mock()
        sdk.me = NS(id=owner)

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
            if modify:
                return NS(chat_id=cid, id=mid, out=owned, sender=NS(is_self=owned),
                          raw_text=body, media=True if caption else None)
            return NS(chat=NS(id=cid), id=mid, outgoing=owned, from_user=NS(is_self=owned),
                      text=None if caption else body, caption=body if caption else None)

        async def edit(cid, mid, text, *, parse_mode):
            if modify:
                assert parse_mode is None
            else:
                assert parse_mode.value == "disabled"
            body, caption, owned = messages[mid]
            assert cid == -7 and owned
            edits.append((modify, mid, text))
            messages[mid] = (text, caption, owned)
            if faults.pop((mid, "ack"), False):
                raise OSError("synthetic lost edit acknowledgement")
            if faults.pop((mid, "wrong_ack"), False):
                return NS(id=mid + 1, chat_id=cid, chat=NS(id=cid))
            return True

        sdk.get_messages = AsyncMock(side_effect=fetch)
        sdk.edit_message = AsyncMock(side_effect=edit)
        sdk.edit_message_text = AsyncMock(side_effect=edit)
        sdk.edit_message_caption = AsyncMock(side_effect=edit)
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
    bridge.pyro.edit_message_caption.assert_awaited_once()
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
    await close(shared)


loop = asyncio.new_event_loop()
asyncio.set_event_loop(loop)
try:
    loop.run_until_complete(exercise())
finally:
    loop.close()
    asyncio.set_event_loop(None)
