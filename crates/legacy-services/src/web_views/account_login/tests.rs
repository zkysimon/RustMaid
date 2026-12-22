use crate::{item, service_modules};
use pyo3::{prelude::*, types::PyDict};
use std::ffi::CString;

#[test]
#[ignore = "requires the pinned SDKs and FastAPI"]
fn account_handlers_and_qr_sdks_use_the_scoped_native_view() {
    crate::run_embedded_test(|py| {
        exercise(
            py,
            include_str!("../../../tests/fixtures/web_account_login.py"),
        )
    });
}

#[test]
#[ignore = "requires the pinned SDKs and Starlette"]
fn managed_passkey_helpers_use_the_matching_native_request() {
    crate::run_embedded_test(|py| {
        exercise(
            py,
            include_str!("../../../tests/fixtures/managed_passkey.py"),
        )
    });
}

fn exercise(py: Python<'_>, fixture: &str) -> PyResult<()> {
    let root = tempfile::tempdir()?;
    let shared = PyDict::new(py);
    let bridge = py.import("unittest.mock")?.call_method0("Mock")?;
    let asyncio = py.import("asyncio")?;
    let event_loop = asyncio.call_method0("new_event_loop")?;
    asyncio.call_method1("set_event_loop", (&event_loop,))?;
    let scope = PyDict::new(py);
    scope.set_item("bridge", &bridge)?;
    scope.set_item("loop", &event_loop)?;
    for dialect in ["modify", "pyro"] {
        scope.set_item(
            dialect,
            service_modules(py, root.path(), &bridge, dialect, &shared)?,
        )?;
    }
    let source = CString::new(fixture).unwrap();
    let result = py.run(&source, Some(&scope), None);
    event_loop.call_method1(
        "run_until_complete",
        (item(&shared, "client")?.call_method0("aclose")?,),
    )?;
    item(&shared, "sqlite")?.call_method0("close")?;
    event_loop.call_method0("close")?;
    asyncio.call_method1("set_event_loop", (py.None(),))?;
    result.inspect_err(|e| e.print(py))
}

#[test]
#[ignore = "requires the pinned SDKs and HTTP client"]
fn interactive_sdk_contract_and_start_rollback() {
    crate::run_embedded_test(|py| exercise(py, INTERACTIVE));
}

const INTERACTIVE: &str = r#"
import asyncio
import inspect
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import AsyncMock, Mock
from httpx2 import AsyncClient, MockTransport, Response
from pyrogram import Client, raw, types
from typing import Optional

check = TestCase()

async def exercise():
    name = "pyromod.methods.sign_in_qrcode"
    p, m = pyro[name], modify[name]
    for module, typ in ((p, Client), (m, "TelegramClient")):
        for method in (module.authorize_by_qrcode, module.start_client):
            assert inspect.iscoroutinefunction(method)
            assert method.__module__ == name
            assert list(inspect.signature(method).parameters) == ["client"]
            assert method.__annotations__ == {"client": typ}
            with check.assertRaises(PermissionError):
                await method(object())
    assert inspect.iscoroutinefunction(p.migrate_to_dc)
    assert p.migrate_to_dc.__annotations__ == {"client": "Client", "dc_id": int}
    assert inspect.iscoroutinefunction(m.ainput)
    params = inspect.signature(m.ainput).parameters
    assert [(s.name, s.kind, s.default) for s in params.values()] == [
        ("prompt", inspect.Parameter.POSITIONAL_OR_KEYWORD, ""),
        ("hide", inspect.Parameter.KEYWORD_ONLY, False),
        ("loop", inspect.Parameter.KEYWORD_ONLY, None),
    ]
    assert m.ainput.__annotations__ == {"prompt":str, "hide":bool, "loop":Optional[asyncio.AbstractEventLoop]}
    with check.assertRaisesRegex(RuntimeError, "login_console"):
        await m.ainput()

    called = []
    async def read(prompt, *, hide):
        called.append((prompt, hide))
        return "  answer  "
    binding = m.login_console.set(SimpleNamespace(read=read))
    try:
        assert await m.ainput("fixture", hide=True, loop=loop) == "  answer  "
        assert await m.ainput(loop=object()) == "  answer  "
        foreign = asyncio.new_event_loop()
        try:
            with check.assertRaises(RuntimeError):
                await m.ainput(loop=foreign)
        finally:
            foreign.close()
        assert called == [("fixture", True), ("", False)]
        async def failed(prompt, *, hide):
            raise ValueError("private failure marker")
        m.login_console.get().read = failed
        try:
            await m.ainput()
        except RuntimeError as error:
            import traceback
            assert "private failure marker" not in "".join(traceback.format_exception(type(error), error, error.__traceback__))
        else:
            raise AssertionError("input failure was suppressed")
    finally:
        m.login_console.reset(binding)

    client = bridge.pyro
    client.connect = AsyncMock(return_value=True)
    client.disconnect = AsyncMock()
    client.storage.is_bot = AsyncMock(return_value=False)
    client.storage.dc_id = AsyncMock()
    client.takeout = True
    client.is_initialized = False
    client.initialize = AsyncMock()
    user = types.User(id=42, first_name="Fixture")
    client.get_me = AsyncMock(return_value=user)
    async def invoke(query):
        if isinstance(query, raw.functions.account.InitTakeoutSession):
            return SimpleNamespace(id=17)
        assert isinstance(query, raw.functions.updates.GetState)
        return object()
    client.invoke = AsyncMock(side_effect=invoke)
    assert await p.start_client(client) is client and client.me is user
    assert client.takeout_id == 17 and client.invoke.await_count == 2
    client.initialize.assert_awaited_once_with()
    client.disconnect.assert_not_awaited()
    client.invoke.side_effect = OSError("fixture failure")
    with check.assertRaises(OSError):
        await p.start_client(client)
    client.disconnect.assert_awaited_once_with()
    client.invoke.side_effect = invoke
    client.get_me.side_effect = OSError("identity lookup failed")
    with check.assertRaises(OSError):
        await p.start_client(client)
    client.disconnect.assert_awaited_once_with()
    client.get_me.side_effect = None

    client.storage.server_address = AsyncMock()
    client.storage.port = AsyncMock()
    bridge.wire.migrate_to_dc = AsyncMock(return_value={"dc_id":4,"server_address":"127.0.0.1","port":443})
    assert await p.migrate_to_dc(client, dc_id=4) is None
    client.storage.dc_id.assert_awaited_once_with(4)
    client.storage.server_address.assert_awaited_once_with("127.0.0.1")
    client.storage.port.assert_awaited_once_with(443)
    bridge.modify.session.set_dc.assert_called_once_with(4, "127.0.0.1", 443)
    bridge.wire.migrate_to_dc.return_value = {"dc_id": 2}
    with check.assertRaises(RuntimeError):
        await p.migrate_to_dc(client, 4)
    assert client.storage.dc_id.await_count == 1

    entered, acknowledged, mirrored = asyncio.Event(), asyncio.Event(), asyncio.Event()
    async def moving(dc):
        entered.set()
        await acknowledged.wait()
        return {"dc_id":dc, "server_address":"127.0.0.1", "port":443}
    bridge.wire.migrate_to_dc = moving
    bridge.modify.session.set_dc.side_effect = lambda *_: mirrored.set()
    task = asyncio.create_task(p.migrate_to_dc(client, 3))
    await entered.wait()
    task.cancel()
    with check.assertRaises(asyncio.CancelledError):
        await task
    with check.assertRaisesRegex(RuntimeError, "in progress"):
        await p.migrate_to_dc(client, 2)
    acknowledged.set()
    await asyncio.wait_for(mirrored.wait(), 2)
    client.storage.dc_id.assert_awaited_with(3)

    # Refuse a control channel for another instance before making any request.
    client.connect = AsyncMock(return_value=False)
    never = AsyncMock()
    async with AsyncClient(base_url="http://other.invalid", transport=MockTransport(never)) as http:
        binding = p.login_console.set(SimpleNamespace(http=http))
        try:
            with check.assertRaisesRegex(PermissionError, "native console origin"):
                await p.authorize_by_qrcode(client)
        finally:
            p.login_console.reset(binding)
    never.assert_not_awaited()

    # A successful-looking HTTP receipt cannot confer an identity on the SDK.
    client.connect = AsyncMock(return_value=False)
    client.get_me.reset_mock()
    async def reply(request):
        return Response(200, json={"status":0,"msg":"ok"})
    async with AsyncClient(base_url="http://127.0.0.1:3333", transport=MockTransport(reply)) as http:
        binding = p.login_console.set(SimpleNamespace(http=http))
        try:
            with check.assertRaisesRegex(RuntimeError, "has not authorized"):
                await p.authorize_by_qrcode(client)
        finally:
            p.login_console.reset(binding)
    client.get_me.assert_not_awaited()

    # The configured non-QR path uses the native phone and code endpoints.
    import json
    pyro["pagermaid.config"].Config.QRCODE_LOGIN = False
    client.connect = AsyncMock(side_effect=[False, True])
    client.takeout = False
    client.invoke.side_effect = invoke
    client.password = None
    paths, prompts = [], []
    steps = iter([("web_login_phone", {"phone":"+15550100"}, 4),
                  ("web_login_code", {"code":"12345"}, 2),
                  ("web_login", {"password":"test password"}, 0)])
    answers = iter(["+15550100", "12345", "test password"])
    async def read(prompt, *, hide):
        prompts.append(hide)
        return next(answers)
    async def phone(request):
        path, expected, status = next(steps)
        paths.append(path)
        assert request.method == "POST" and request.url.path.endswith("/" + path)
        assert json.loads(request.content) == expected
        return Response(200, json={"status":status, "msg":"ok"})
    async with AsyncClient(base_url="http://127.0.0.1:3333", transport=MockTransport(phone)) as http:
        binding = p.login_console.set(SimpleNamespace(http=http, read=read))
        try:
            assert await p.start_client(client) is client
        finally:
            p.login_console.reset(binding)
    assert prompts == [False, True, True] and len(paths) == 3

loop.run_until_complete(exercise())
"#;
