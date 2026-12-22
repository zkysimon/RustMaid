use pagermaid_legacy_facade::install;
use pyo3::{ffi::c_str, prelude::*, types::PyDict};
use std::fs;

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn pyro_conversation_methods_preserve_arguments_ownership_and_cleanup() {
    Python::with_gil(|py| check(py).inspect_err(|error| error.print(py))).unwrap();
}

fn check(py: Python<'_>) -> PyResult<()> {
    let root = tempfile::tempdir()?;
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins)?;
    fs::write(plugins.join("conversation_methods.py"), PROBE)?;
    fs::create_dir(root.path().join("data"))?;
    fs::write(
        root.path().join("data/plugin_dialects.json"),
        r#"{"conversation_methods":"pyro"}"#,
    )?;
    let scope = PyDict::new(py);
    py.run(
        c_str!(
            r#"
import asyncio
from types import SimpleNamespace
from pyrogram import Client
from telethon import TelegramClient
from telethon.sessions import MemorySession
loop = asyncio.new_event_loop()
asyncio.set_event_loop(loop)
bridge = SimpleNamespace(
    pyro=Client("conversation", api_id=1, api_hash="offline", in_memory=True, no_updates=True),
    modify=TelegramClient(MemorySession(), 1, "offline"),
)
"#
        ),
        Some(&scope),
        None,
    )?;
    let bridge = scope.get_item("bridge")?.unwrap();
    let runtime = install(py, root.path(), &bridge)?.into_bound(py);
    let issues = runtime.call_method0("issues")?;
    assert_eq!(issues.len()?, 0, "{issues}");
    let event_loop = scope.get_item("loop")?.unwrap();
    let probe = bridge
        .getattr("pyro")?
        .call_method0("_check_conversation_methods")?;
    event_loop.call_method1("run_until_complete", (probe,))?;
    event_loop.call_method1("run_until_complete", (runtime.call_method0("shutdown")?,))?;
    event_loop.call_method0("close")?;
    Ok(())
}

const PROBE: &str = r#"
import asyncio
import contextvars
import inspect
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import AsyncMock, Mock, patch
from pagermaid import bot
from pyrogram.raw.types import InputPeerUser
from pyromod.listen.listen import Conversation as ListenerConversation
from pyromod.utils.conversation import Conversation
from pyromod.utils.errors import AlreadyInConversationError, ListenerCanceled, TimeoutConversationError

async def check_sends(case):
    for name in ("send_message", "send_media_group", "send_photo", "send_document",
                 "send_sticker", "send_video", "send_voice"):
        conv = bot.conversation("alice", once_timeout=0, filters=object())
        method = vars(Conversation)[name]
        bound = getattr(conv, name)
        case.assertIs(bound.__func__, method)
        case.assertTrue(inspect.isfunction(method))
        case.assertFalse(inspect.iscoroutinefunction(method))
        case.assertTrue(inspect.iscoroutinefunction(method.__wrapped__))
        for function in (method, method.__wrapped__):
            case.assertEqual(function.__name__, name)
            case.assertEqual(function.__qualname__, f"Conversation.{name}")
            case.assertEqual(function.__module__, "pyromod.utils.conversation")
            case.assertEqual(str(inspect.signature(function)), "(self, *args, **kwargs)")
        case.assertEqual(str(inspect.signature(bound)), "(*args, **kwargs)")

        payload, extra = object(), object()
        with patch.object(bot, name, new_callable=AsyncMock) as sdk:
            case.assertIs(await method(self=conv), sdk.return_value)
            sdk.assert_awaited_once_with("alice")
            failure = asyncio.TimeoutError("SDK send timed out")
            sdk.side_effect = failure
            with case.assertRaises(asyncio.TimeoutError) as raised:
                await bound(timeout=None)
            case.assertIs(raised.exception, failure)
            sdk.assert_awaited_with("alice", timeout=None)

        with patch.object(bot, name, autospec=True) as sdk:
            invalid = bound(payload, chat_id=72)
            with case.assertRaises(TypeError):
                await invalid
            sdk.assert_not_called()

        with patch.object(bot, name, new_callable=AsyncMock) as initial:
            pending = bound(payload, extra, caption=payload, timeout=0, filters=None)
            case.assertTrue(inspect.iscoroutine(pending))
            initial.assert_not_called()
        peer = InputPeerUser(user_id=71, access_hash=0)
        with patch.object(bot, "resolve_peer", AsyncMock(return_value=peer)):
            async with conv:
                case.assertEqual(conv._chat_id, 71)
        case.assertIs(getattr(conv, name).__func__, method)
        with case.assertRaisesRegex(asyncio.CancelledError, "^The conversation was cancelled before$"):
            bound(payload)
        # A coroutine obtained before cancellation still sends, using the current SDK method and chat.
        with patch.object(bot, name, new_callable=AsyncMock) as current:
            case.assertIs(await pending, current.return_value)
            current.assert_awaited_once_with(71, payload, extra, caption=payload, timeout=0, filters=None)
        initial.assert_not_called()

async def check_dynamic_sends(case):
    for name in ("send_audio", "send_animation", "send_video_note"):
        conv = bot.conversation(72)
        case.assertFalse(hasattr(Conversation, name))
        with patch.object(bot, name, new_callable=AsyncMock) as sdk:
            bound = getattr(conv, name)
            conv.cancel()
            with case.assertRaises(asyncio.CancelledError):
                getattr(conv, name)
            case.assertIs(await bound("file", duration=0), sdk.return_value)
            sdk.assert_awaited_once_with(72, "file", duration=0)

async def check():
    case = TestCase()
    await check_sends(case)
    await check_dynamic_sends(case)
    case.assertIs(Conversation, ListenerConversation)
    sample = bot.conversation("alice")
    case.assertIs(type(sample), Conversation)
    case.assertIs(type(sample._once_timeout), int)
    case.assertEqual(sample._once_timeout, 60)
    case.assertIsNone(bot.conversation("alice", once_timeout=None)._once_timeout)
    case.assertEqual(Conversation.__init__.__annotations__, {"chat_id": int | str, "once_timeout": int})
    init = inspect.signature(Conversation.__init__)
    case.assertEqual(inspect.signature(Conversation), init.replace(parameters=list(init.parameters.values())[1:]))
    for name, params, asynchronous in (
        ("__init__", "self, client, chat_id, once_timeout=60, filters=None", False),
        ("__aexit__", "self, exc_type, exc_val, exc_tb", True),
        ("cancel", "self", False),
        ("get_response", "self, filters=None, timeout=None", False),
        ("ask", "self, text, filters=None, timeout=None, *args, **kwargs", False),
        ("mark_as_read", "self, message=None", False),
    ):
        method = vars(Conversation)[name]
        case.assertTrue(inspect.isfunction(method), name)
        case.assertIs(inspect.iscoroutinefunction(method), asynchronous, name)
        sig = inspect.signature(method)
        cleaned = sig.replace(parameters=[p.replace(annotation=p.empty) for p in sig.parameters.values()])
        case.assertEqual(str(cleaned), "(" + params + ")")
        case.assertIs(getattr(sample, name).__func__, method)
    for name in ("ask", "get_response"):
        case.assertTrue(inspect.iscoroutinefunction(getattr(Conversation, name).__wrapped__))

    default_filter = object()
    client = SimpleNamespace(listening={}, _mod_conversations={}, get_chat=AsyncMock(return_value=SimpleNamespace(id=71)))
    def clear(chat_id, future):
        if (wait := client.listening.get(chat_id)) is not None and wait["future"] is future:
            del client.listening[chat_id]
    client.clear_listener = Mock(side_effect=clear)
    client.cancel_listener = Mock(side_effect=lambda chat: client.listening.pop(chat)["future"].set_exception(ListenerCanceled()))
    client.read_chat_history = Mock(return_value=object())
    question = SimpleNamespace(id=3)
    answer = SimpleNamespace(id=4)
    conv = Conversation(client=None, chat_id=0)
    Conversation.__init__(self=conv, client=client, chat_id="alice", once_timeout=None, filters=default_filter)
    case.assertIsNone(conv._scope)
    case.assertIs(conv._cancelled, False)
    case.assertIsNone(conv._once_timeout)
    case.assertIs(conv._filters, default_filter)

    async def send(chat, text, *extra, **options):
        case.assertEqual((chat, text, extra, options), ("alice", "prompt", ("extra",), {"reply_to_message_id": 1}))
        wait = client.listening[71]
        case.assertIs(wait["owner"], conv)
        case.assertIs(wait["filters"], default_filter)
        case.assertIs(wait["sending"], True)
        wait["future"].set_result(answer)
        return question
    client.send_message = AsyncMock(side_effect=send)
    pending = Conversation.ask(conv, "prompt", None, None, "extra", reply_to_message_id=1)
    case.assertTrue(inspect.iscoroutine(pending))
    client.get_chat.assert_not_called()
    case.assertIs(await pending, answer)
    case.assertIs(answer.request, question)
    case.assertEqual(conv._chat_id, 71)
    client.get_chat.assert_awaited_once_with("alice")
    case.assertFalse(client.listening)

    client.send_message = AsyncMock(return_value=object())
    with case.assertRaises(AttributeError):
        await Conversation.ask(self=conv, text="no request id")
    case.assertFalse(client.listening)

    replacement = Conversation(client, 71)
    async def replace_finished_wait(chat, text):
        nonlocal following
        client.listening[chat]["future"].set_result(answer)
        following = asyncio.create_task(replacement.get_response())
        await asyncio.sleep(0)
        return question
    following = None
    client.send_message = replace_finished_wait
    case.assertIs(await conv.ask("fast reply"), answer)
    case.assertIs(client.listening[71]["owner"], replacement)
    client.listening[71]["future"].set_result(answer)
    case.assertIs(await following, answer)

    wait = asyncio.create_task(Conversation.get_response(self=conv, filters=False))
    await asyncio.sleep(0)
    case.assertIs(client.listening[71]["filters"], False)
    foreign = Conversation(client, 71)
    Conversation.cancel(self=foreign)
    client.cancel_listener.assert_not_called()
    with case.assertRaises(AlreadyInConversationError):
        await Conversation(client, 71).get_response()
    case.assertIsNone(Conversation.cancel(self=conv))
    client.cancel_listener.assert_called_once_with(71)
    with case.assertRaises(ListenerCanceled):
        await wait
    for call in (lambda: conv.get_response(), lambda: Conversation.ask(self=conv)):
        with case.assertRaisesRegex(asyncio.CancelledError, "The conversation was cancelled before"):
            call()

    for message, max_id in ((None, 0), (False, 0), (answer, 4)):
        result = Conversation.mark_as_read(self=conv, message=message)
        case.assertIs(result, client.read_chat_history.return_value)
        client.read_chat_history.assert_called_with(71, max_id=max_id)

    timed = Conversation(client, 71, once_timeout=0)
    with case.assertRaises(TimeoutConversationError) as expired:
        await timed.get_response()
    case.assertIsInstance(expired.exception.__cause__, asyncio.TimeoutError)
    case.assertFalse(client.listening)
    late = timed.get_response()
    timed.cancel()
    with case.assertRaises(asyncio.CancelledError):
        await late
    case.assertFalse(client.listening)

    async def resolve(chat):
        return InputPeerUser(user_id=chat, access_hash=0)
    with patch.object(bot, "resolve_peer", resolve):
        async with bot.conversation(81) as outer:
            async with bot.conversation(82):
                child = asyncio.create_task(bot.listen(81))
                await asyncio.sleep(0)
                case.assertIs(bot.listening[81]["owner"], outer)
                bot.listening[81]["future"].set_result(answer)
                case.assertIs(await child, answer)
            # A caller outside this context can wait through the explicit owner.
            outsider = contextvars.Context()
            unauthorized = outsider.run(asyncio.create_task, bot.listen(81))
            with case.assertRaises(AlreadyInConversationError):
                await unauthorized
            authorized = outsider.run(asyncio.create_task, outer.get_response())
            await asyncio.sleep(0)
            case.assertIs(bot.listening[81]["owner"], outer)
            bot.listening[81]["future"].set_result(answer)
            case.assertIs(await authorized, answer)
        owned = await bot.conversation(82).__aenter__()
        exiting = Conversation.__aexit__(self=owned, exc_type=None, exc_val=None, exc_tb=None)
        case.assertIs(bot._mod_conversations[82], owned)
        case.assertIsNone(await exiting)
        case.assertNotIn(82, bot._mod_conversations)

bot._check_conversation_methods = check
"#;
