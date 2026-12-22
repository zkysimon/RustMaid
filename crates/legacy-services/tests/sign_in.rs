use pagermaid_legacy_services::service_modules;
use pyo3::{prelude::*, types::PyDict};

#[test]
fn passkey_imports_models_and_sdk_calls_on_one_offline_connection() -> PyResult<()> {
    Python::with_gil(|py| {
        let root = tempfile::tempdir()?;
        let shared = PyDict::new(py);
        let bridge = py.import("unittest.mock")?.call_method0("Mock")?;
        let asyncio = py.import("asyncio")?;
        let event_loop = asyncio.call_method0("new_event_loop")?;
        asyncio.call_method1("set_event_loop", (&event_loop,))?;
        let scope = PyDict::new(py);
        for dialect in ["modify", "pyro"] {
            scope.set_item(
                dialect,
                service_modules(py, root.path(), &bridge, dialect, &shared)?,
            )?;
        }
        scope.set_item("loop", &event_loop)?;
        let result = py.run(
            pyo3::ffi::c_str!(r#"
import base64
import inspect
import json
import logging
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import AsyncMock

from pydantic import BaseModel, ValidationError
from pyrogram import Client, raw, types
from pyrogram.errors import BadRequest, SessionPasswordNeeded

check = TestCase()
name = "pyromod.methods.sign_in_passkey"
methods = pyro[name]
assert pyro["pyromod"].methods.sign_in_passkey is methods
assert name not in modify
page = modify["pagermaid.web.api.web_login_passkey"]
assert page is pyro["pagermaid.web.api.web_login_passkey"]
assert page.UserModel is pyro["pagermaid.web.api.web_login"].UserModel
assert page.web_login is pyro["pagermaid.web.api.web_login"].web_login
assert page.CredentialModel is methods.CredentialModel
assert page.authorize_by_passkey_web is methods.authorize_by_passkey_web
assert page.get_passkey_options is methods.get_passkey_options

for model, fields in (
    (methods.CredentialResponseModel, ["authenticatorData", "clientDataJSON", "signature", "userHandle"]),
    (methods.CredentialModel, ["id", "rawId", "type", "response"]),
    (methods.PasskeyLoginOptionsModel, ["challenge", "rpId", "timeout", "userVerification"]),
):
    assert issubclass(model, BaseModel) and model.__module__ == name
    assert list(model.model_fields) == fields
    assert model.model_json_schema()["required"] == fields
    with check.assertRaises(ValidationError):
        model()
assert methods.CredentialModel.model_fields["response"].annotation is methods.CredentialResponseModel
for function in (methods.get_passkey_options, methods.authorize_by_passkey, methods.authorize_by_passkey_web):
    assert inspect.iscoroutinefunction(function) and function.__module__ == name
    assert inspect.signature(function).parameters["client"].annotation == "Client"
assert inspect.signature(methods.get_passkey_options).return_annotation is methods.PasskeyLoginOptionsModel
assert inspect.signature(methods.authorize_by_passkey).parameters["credential"].annotation is methods.CredentialModel
assert inspect.signature(methods.authorize_by_passkey_web).parameters["password"].default is None

class OfflineConnection:
    # Exercise the pinned SDK's real invoke method. Its existing session
    # endpoint only records calls and returns the reply selected by the test.
    invoke = inspect.unwrap(Client.invoke)
    is_connected = True
    no_updates = False
    takeout_id = None
    sleep_threshold = 0
    api_id = 1234
    api_hash = "offline-application"
    password = None

    def __init__(self):
        self.session = SimpleNamespace(invoke=AsyncMock())
        self.fetch_peers = AsyncMock()
        self.storage = SimpleNamespace(user_id=AsyncMock(), is_bot=AsyncMock())
        self.check_password = AsyncMock()
        self.get_password_hint = AsyncMock(return_value="offline hint")

async def exercise():
    client = OfflineConnection()
    endpoint = client.session.invoke
    data = dict(challenge="fixture", rpId="example.invalid", timeout=45000, userVerification="required")
    endpoint.return_value = raw.types.auth.PasskeyLoginOptions(
        options=raw.types.DataJSON(data=json.dumps({"publicKey": {**data, "timeout": "45000"}}))
    )
    pending = methods.get_passkey_options(client=client)
    endpoint.assert_not_awaited()
    options = await pending
    assert type(options) is methods.PasskeyLoginOptionsModel and options.model_dump() == data
    request = endpoint.await_args.kwargs["query"]
    assert type(request) is raw.functions.auth.InitPasskeyLogin
    assert (request.api_id, request.api_hash) == (client.api_id, client.api_hash)
    endpoint.return_value.options.data = '{"publicKey":{}}'
    with check.assertRaises(ValidationError):
        await methods.get_passkey_options(client)

    # Deliberately non-verifiable transport markers. The endpoint does not sign
    # them or run a verifier. Keep the exact JSON text and both identifier fields.
    client_data = b'{ "fixture" : true }\r\n'
    model = page.CredentialModel(
        type="public-key", id="opaque-id", rawId="/w==", response=dict(
            authenticatorData="/w==", clientDataJSON=base64.b64encode(client_data).decode(),
            signature="-w", userHandle=base64.b64encode(b"opaque-handle").decode(),
        ),
    )
    assert type(model.response) is methods.CredentialResponseModel
    assert page.CredentialModel.model_validate_json(model.model_dump_json()) == model
    with check.assertRaises(ValidationError):
        methods.CredentialResponseModel(**{**model.response.model_dump(), "userHandle": None})
    endpoint.reset_mock()
    endpoint.side_effect = BadRequest()
    with check.assertRaises(BadRequest):
        await methods.authorize_by_passkey(client=client, credential=model)
    endpoint.assert_awaited_once()
    assert endpoint.await_args.kwargs["retries"] == 1
    finish = endpoint.await_args.kwargs["query"]
    assert type(finish) is raw.functions.auth.FinishPasskeyLogin
    assert finish.from_dc_id is finish.from_auth_key_id is None
    key = finish.credential
    assert type(key) is raw.types.InputPasskeyCredentialPublicKey
    assert (key.id, key.raw_id) == (model.id, "_w")
    response = key.response
    assert type(response) is raw.types.InputPasskeyResponseLogin
    assert response.client_data.data.encode() == client_data
    assert response.authenticator_data == b"\xff" and response.signature == b"\xfb"
    assert response.user_handle == "opaque-handle"
    client.storage.user_id.assert_not_awaited()

    endpoint.reset_mock()
    for field, bad in (("signature", "!invalid"), ("clientDataJSON", "/w=="), ("userHandle", "/w==")):
        broken = model.model_copy(deep=True)
        setattr(broken.response, field, bad)
        with check.assertRaises(ValueError) as raised:
            await methods.authorize_by_passkey(client, broken)
        assert bad not in str(raised.exception)
    with check.assertRaises(ValueError):
        await methods.authorize_by_passkey(client, model.model_copy(update={"type": "unknown"}))
    endpoint.assert_not_awaited()

    endpoint.side_effect = SessionPasswordNeeded()
    with check.assertRaises(methods.QRCodeWebNeedPWDError) as required:
        await page.authorize_by_passkey_web(client, model)
    assert required.exception.hint == "offline hint"
    assert required.exception.__cause__ is endpoint.side_effect
    client.check_password.assert_not_awaited()
    client.password = "rejected offline default"
    client.check_password.side_effect = BadRequest()
    with check.assertRaises(BadRequest) as rejected:
        await page.authorize_by_passkey_web(client, model)
    assert rejected.exception is client.check_password.side_effect
    client.check_password.assert_awaited_once_with("rejected offline default")
    assert client.password is None
    client.check_password.reset_mock(side_effect=True)
    endpoint.reset_mock()
    client.check_password.return_value = object()
    assert await page.authorize_by_passkey_web(client, password="fixture") is client.check_password.return_value
    client.check_password.assert_awaited_once_with("fixture")
    endpoint.assert_not_awaited()
    assert client.password is None

    endpoint.side_effect = None
    endpoint.return_value = raw.types.auth.AuthorizationSignUpRequired()
    assert await methods.authorize_by_passkey(client, model) is None
    client.storage.user_id.assert_not_awaited()
    # Only the SDK reply supplies the user ID written to the caller's storage.
    endpoint.return_value = raw.types.auth.Authorization(user=raw.types.User(id=42, first_name="Fixture"))
    user = await methods.authorize_by_passkey(client, model)
    assert isinstance(user, types.User) and user.id == 42
    client.storage.user_id.assert_awaited_once_with(42)
    client.storage.is_bot.assert_awaited_once_with(False)

    endpoint.reset_mock()
    packet_log = logging.getLogger("pyrogram.session.session")
    previous = packet_log.level
    try:
        packet_log.setLevel(logging.DEBUG)
        with check.assertRaises(RuntimeError):
            await methods.authorize_by_passkey(client, model)
    finally:
        packet_log.setLevel(previous)
    client._pagermaid_account = object()
    for operation in (
        lambda: page.get_passkey_options(client),
        lambda: methods.authorize_by_passkey(client, model),
        lambda: page.authorize_by_passkey_web(client, password="fixture"),
    ):
        with check.assertRaises(NotImplementedError):
            await operation()
    endpoint.assert_not_awaited()
    client.check_password.assert_awaited_once()

loop.run_until_complete(exercise())
"#),
            Some(&scope), None,
        );
        let close = shared.get_item("client")?.unwrap().call_method0("aclose")?;
        event_loop.call_method1("run_until_complete", (close,))?;
        shared.get_item("sqlite")?.unwrap().call_method0("close")?;
        event_loop.call_method0("close")?;
        asyncio.call_method1("set_event_loop", (py.None(),))?;
        result
    })
}
