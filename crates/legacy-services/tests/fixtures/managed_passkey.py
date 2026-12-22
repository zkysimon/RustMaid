"""Managed SDK helpers reuse the authorized HTTP operation, even when raw SDK calls exist."""
import asyncio
from unittest import TestCase
from unittest.mock import AsyncMock, Mock

from pyrogram import errors, types
from starlette.requests import Request

sdk = pyro["pyromod.methods.sign_in_passkey"]
api = pyro["pagermaid.web.api"]
path = "/pagermaid/api/web_login_passkey"
client = bridge.pyro
client.invoke = Mock(side_effect=AssertionError("unexpected managed raw invocation"))
client.check_password = Mock(side_effect=AssertionError("unexpected managed password invocation"))
client.password = "unused SDK default"

options = dict(challenge="offline", timeout=45000, rpId="example.invalid", userVerification="required")
assertion = sdk.CredentialModel(id="opaque", rawId="transport-id", type="public-key", response={
    "authenticatorData": "opaque-data", "clientDataJSON": "original-json",
    "signature": "opaque-signature", "userHandle": "opaque-user",
})
user = types.User(id=42, first_name="Fixture")
client.get_me = AsyncMock(return_value=user)
reply = {"status": 1, "msg": "Success", "content": options}
calls = []
check = TestCase()


def scope(method, endpoint=path):
    request = Request({"type": "http", "method": method, "path": endpoint,
                       "headers": [(b"host", b"localhost"), (b"token", b"fixture-session")]})
    return api._management_request(request)


async def forward(view, data, headers):
    assert headers == {"host": "localhost", "token": "fixture-session"}
    calls.append((view, data))
    return {"receipt": len(calls), "value": reply.copy()}


async def exercise():
    bridge.wire.web_view = forward
    with check.assertRaises(PermissionError):
        await sdk.get_passkey_options(client)
    with scope("GET"):
        result = await sdk.get_passkey_options(client=client)
        assert type(result) is sdk.PasskeyLoginOptionsModel and result.model_dump() == options
        with check.assertRaises(PermissionError):
            await sdk.authorize_by_passkey(client, assertion)
    assert calls == [("get_passkey_parameters", None)]
    with scope("GET"):
        reply.update(status=2, msg="需要密码", content="fixture hint")
        with check.assertRaises(errors.SessionPasswordNeeded):
            await sdk.get_passkey_options(client)
        reply.update(status=3, msg="通行密钥登录已过期，请重新获取登录参数")
        with check.assertRaises(errors.AuthTokenExpired):
            await sdk.get_passkey_options(client)
    assert calls == [("get_passkey_parameters", None)] * 3

    with scope("POST"):
        with check.assertRaises(ValueError):
            await sdk.authorize_by_passkey_web(client)
        reply.update(status=2, msg="需要密码", content="fixture hint")
        with check.assertRaises(errors.SessionPasswordNeeded):
            await sdk.authorize_by_passkey(client, assertion)
        with check.assertRaises(sdk.QRCodeWebNeedPWDError) as required:
            await sdk.authorize_by_passkey_web(client, assertion)
        assert required.exception.hint == "fixture hint"
        assert isinstance(required.exception.__cause__, errors.SessionPasswordNeeded)
        assert calls[3:] == [("verify_passkey", assertion.model_dump())] * 2
        with check.assertRaises(PermissionError):
            await sdk.authorize_by_passkey_web(client, password="fixture password")
        reply.update(status=3, msg="通行密钥登录已过期，请重新获取登录参数")
        with check.assertRaises(errors.AuthTokenExpired):
            await sdk.authorize_by_passkey(client, assertion)
        client.get_me.assert_not_called()
        reply.update(status=0, msg="登录成功")
        assert await sdk.authorize_by_passkey(client, assertion) is user

    with scope("POST", path + "_2fa"):
        reply.update(status=2, msg="密码错误")
        with check.assertRaises(errors.PasswordHashInvalid):
            await sdk.authorize_by_passkey_web(client, password="incorrect fixture")
        assert calls[-1] == ("verify_2fa", {"password": "incorrect fixture"})
        reply.update(status=0, msg="已登录")
        assert await sdk.authorize_by_passkey_web(client, password="accepted fixture") is user
        assert calls[-1] == ("verify_2fa", {"password": "accepted fixture"})

    gate = asyncio.Event()
    async def late():
        await gate.wait()
        await sdk.get_passkey_options(client)
    with scope("GET"):
        task = asyncio.create_task(late())
    gate.set()
    with check.assertRaises(PermissionError):
        await task
    assert len(calls) == 9 and client.get_me.await_count == 2
    client.invoke.assert_not_called()
    client.check_password.assert_not_called()


loop.run_until_complete(exercise())
