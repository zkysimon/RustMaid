import asyncio
import inspect
from unittest import TestCase
from unittest.mock import AsyncMock, Mock

from httpx2 import ASGITransport, AsyncClient
from pyrogram import Client, errors as pyro_errors, types as pyro_types
from starlette.requests import Request
from telethon import errors as modify_errors, types as modify_types


api = pyro["pagermaid.web.api"]
web = pyro["pagermaid.web"]
web.Config.WEB_SECRET_KEY = "private-fixture-key-on-asgi-mount-32"
web.Config.WEB_ORIGINS = []
login = api.web_login
passkey = api.web_login_passkey
qr = "/pagermaid/api/web_login"
pk = "/pagermaid/api/web_login_passkey"
signed = {"id": "opaque-id", "rawId": "raw", "type": "public-key", "response": {
    "authenticatorData": "opaque data", "clientDataJSON": "opaque JSON",
    "signature": "opaque assertion", "userHandle": "opaque handle",
}}
ticket = "offline-native-session"
pending = {"status": 1, "msg": "未扫码", "content": "tg://login?token=offline"}
hint = {"status": 2, "msg": "需要密码", "content": "fixture hint"}
success = {"status": 0, "msg": "登录成功"}
check = TestCase()


def request(method="GET", path=qr, **scope):
    return Request(dict({"type": "http", "method": method, "path": path, "headers": [
        (b"host", b"localhost"), (b"cookie", b"unrelated=ignored; token_ck=" + ticket.encode())
    ]}, **scope))


async def exercise():
    assert modify["pagermaid.web.api.web_login"] is login
    assert modify["pagermaid.web.api.web_login_passkey"] is passkey
    namespace = "pyromod.methods.sign_in_qrcode"
    assert login.authorize_by_qrcode_web is pyro[namespace].authorize_by_qrcode_web
    for fn, body_name, model in [
        (login.web_login_qrcode, None, None), (login.web_login_password, "user", login.UserModel),
        (passkey.get_passkey_parameters, None, None), (passkey.verify_passkey, "credential", passkey.CredentialModel),
        (passkey.verify_2fa, "user", login.UserModel),
    ]:
        assert inspect.iscoroutinefunction(fn)
        params = inspect.signature(fn).parameters
        assert list(params) == ([] if model is None else [body_name])
        if model:
            assert params[body_name].annotation is model
        with check.assertRaises(PermissionError):
            await fn(*([] if model is None else [object()]))

    # The worker wire is the only test double in the ASGI path. The web
    # crate's companion test authenticates actual sessions at the native router.
    replies = {
        "web_login_qrcode": pending,
        "web_login_password": {"status": 2, "msg": "密码错误", "content": "fixture hint"},
        "get_passkey_parameters": {"status": 1, "msg": "Success", "content": {"challenge": "offline"}},
        "verify_passkey": success, "verify_2fa": success,
    }
    received = []
    async def forward(view, data, headers):
        if (headers.get("token") or headers.get("token_ck")) != ticket:
            raise RuntimeError("Web management permission denied")
        received.append((view, data, headers))
        return {"receipt": len(received), "value": replies[view]}

    bridge.wire.web_view = forward
    bridge.wire.finish_web_views = Mock()
    facade = web.Web()
    facade.init_web()
    async with AsyncClient(transport=ASGITransport(app=facade.app), base_url="http://localhost", trust_env=False) as client:
        for verb, path, name, data in [
            ("GET", qr, "web_login_qrcode", None),
            ("POST", qr, "web_login_password", {"password": "fixture"}),
            ("GET", pk, "get_passkey_parameters", None),
            ("POST", pk, "verify_passkey", signed),
            ("POST", pk + "_2fa", "verify_2fa", {"password": "fixture"}),
        ]:
            response = await client.request(verb, path, json=data, headers={
                "cookie": "unrelated=private; token_ck=" + ticket, "origin": "http://localhost",
                "sec-fetch-site": "same-origin", "authorization": "ignored header",
            })
            assert response.status_code == 200, (name, response.status_code)
            assert response.json() == replies[name]
            assert response.headers["cache-control"] == "no-store"
            assert received[-1] == (name, data, {
                "host": "localhost", "token_ck": ticket, "origin": "http://localhost", "sec_fetch_site": "same-origin"
            })
            bridge.wire.finish_web_views.assert_called_with([len(received)])

        for verb, path, headers in [
            ("GET", qr, {}), ("POST", pk + "_2fa", {"cookie": "token_ck=" + ticket, "origin": "https://other.invalid"}),
            ("GET", qr, {"token": "wrong"}), ("DELETE", pk, {"token": ticket}),
        ]:
            assert (await client.request(verb, path, headers=headers, json={"password": "fixture"})).status_code >= 400
        invalid = await client.post(pk, headers={"token": ticket}, json={"response": {"signature": "malformed-opaque-input"}})
        assert invalid.status_code == 422 and "malformed-opaque-input" not in invalid.text
        local = await client.post("/pagermaid/api/login", json={"password": web.Config.WEB_SECRET_KEY})
        assert local.status_code == 200 and local.json()["status"] == 0
        assert (await client.get(qr)).status_code == 403
        assert len(received) == 5

    for wrong in [
        request("POST"), request(path="/other/web_login"), request(path=qr + "/"),
        request(raw_path=b"/pagermaid/api/%77eb_login"), request(root_path="/other"),
        request(headers=[(b"host", b"localhost")]),
    ]:
        with api._management_request(wrong), check.assertRaises(PermissionError):
            await login.web_login_qrcode()

    for modules, dialect, cls, need, expired, invalid_pw in [
        (pyro, "pyro", pyro_types.User, pyro_errors.SessionPasswordNeeded, pyro_errors.AuthTokenExpired, pyro_errors.PasswordHashInvalid),
        (modify, "modify", modify_types.User, modify_errors.SessionPasswordNeededError, modify_errors.AuthTokenExpiredError, modify_errors.PasswordHashInvalidError),
    ]:
        sdk, client = modules[namespace], getattr(bridge, dialect)
        assert sdk is modules["pyromod"].methods.sign_in_qrcode
        assert inspect.signature(sdk.sign_in_qrcode).parameters["client"].annotation == (Client if dialect == "pyro" else "TelegramClient")
        assert inspect.signature(sdk.authorize_by_qrcode_web).parameters["password"].default is None
        user = cls(id=17, first_name="Fixture")
        client.get_me = AsyncMock(return_value=user)
        with check.assertRaises(PermissionError):
            await sdk.sign_in_qrcode(client)
        with api._management_request(request()):
            with check.assertRaises(PermissionError):
                await sdk.sign_in_qrcode(object())
            replies["web_login_qrcode"] = pending
            assert await sdk.sign_in_qrcode(client) == pending["content"]
            with check.assertRaises(sdk.QRCodeWebCodeError) as needed:
                await sdk.authorize_by_qrcode_web(client)
            assert needed.exception.code == pending["content"]
            assert pending["content"] not in str(needed.exception)
            replies["web_login_qrcode"] = hint
            with check.assertRaises(need):
                await sdk.sign_in_qrcode(client)
            with check.assertRaises(sdk.QRCodeWebNeedPWDError) as required:
                await sdk.authorize_by_qrcode_web(client)
            assert isinstance(required.exception.__cause__, need)
            assert required.exception.hint == (hint["content"] if dialect == "pyro" else "")
            replies["web_login_qrcode"] = {"status": 3, "msg": "登录状态过期，请重新扫码登录"}
            with check.assertRaises(expired):
                await sdk.sign_in_qrcode(client)
            client.get_me.assert_not_awaited()
            replies["web_login_qrcode"] = success
            assert await sdk.sign_in_qrcode(client) is user
            client.get_me.assert_awaited_once_with()
        with api._management_request(request("POST")):
            with check.assertRaises(invalid_pw):
                await sdk.authorize_by_qrcode_web(client, "fixture")
            replies["web_login_password"] = success
            assert await sdk.authorize_by_qrcode_web(client, password="fixture") is user
            replies["web_login_password"] = {"status": 2, "msg": "密码错误", "content": ""}
        with api._management_request(request()):
            gate = asyncio.Event()
            async def after_request():
                await gate.wait()
                with check.assertRaises(PermissionError):
                    await sdk.sign_in_qrcode(client)
            child = asyncio.create_task(after_request())
        gate.set()
        await child


loop.run_until_complete(exercise())
