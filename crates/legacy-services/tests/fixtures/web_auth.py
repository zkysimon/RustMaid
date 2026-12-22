"""In-memory ASGI requests against the real optional FastAPI runtime."""
import asyncio
import contextvars
import inspect
import json
import secrets
from http.cookies import SimpleCookie

from fastapi import Depends, FastAPI, HTTPException, Request
from pydantic import ValidationError


def denied(call):
    try:
        call()
    except HTTPException as exc:
        assert exc.status_code in {400, 403}
    else:
        raise AssertionError("no current authenticated console request")


async def request(app, method, path, *, form=None, headers=(), host="localhost", peer="127.0.0.1",
                  server="127.0.0.1", scheme="http"):
    payload = b"" if form is None else json.dumps(form).encode()
    fields = [("host", host), *headers]
    if form is not None:
        fields.append(("content-type", "application/json"))
    scope = {
        "type": "http", "asgi": {"version": "3.0", "spec_version": "2.4"}, "http_version": "1.1",
        "scheme": scheme, "method": method, "root_path": "", "path": path, "raw_path": path.encode(),
        "query_string": b"", "client": (peer, 4242), "server": (server, 443 if scheme == "https" else 80),
        "headers": [(k.encode(), v.encode()) for k, v in fields],
    }
    messages = []

    async def receive():
        return {"type": "http.request", "body": payload, "more_body": False}

    async def send(message):
        messages.append(message)

    await app(scope, receive, send)
    start, *body = messages
    assert start["type"] == "http.response.start"
    data = b"".join(m.get("body", b"") for m in body)
    return start["status"], dict(start["headers"]), json.loads(data)


async def exercise():
    global issued, reissued, short_reissued
    assert inspect.iscoroutinefunction(login.login)
    assert login.login is login.login
    params = inspect.signature(login.login).parameters
    assert list(params) == ["user"] and params["user"].annotation is login.UserModel
    assert params["user"].kind is inspect.Parameter.POSITIONAL_OR_KEYWORD
    assert params["user"].default is inspect.Parameter.empty
    assert login.UserModel(password=None).password is None
    try:
        login.UserModel(password=["invalid"])
    except ValidationError:
        pass
    else:
        raise AssertionError("password must be a string")
    denied(utils.create_token)
    policy = utils._request_policy
    assert inspect.iscoroutinefunction(policy) and policy is utils._request_policy
    assert inspect.signature(policy).parameters["request"].annotation is Request
    app = FastAPI(dependencies=[Depends(policy)])
    app.include_router(login.route)
    dependency = utils.authentication()
    record = {}
    entered = asyncio.Event()
    release = asyncio.Event()

    @app.get("/policy-only")
    async def policy_only():
        denied(utils.create_token)
        return True

    @app.get("/read", dependencies=[dependency])
    async def read():
        record["reissued"] = utils.create_token()
        record["context"] = contextvars.copy_context()
        return {"ok": True}

    @app.post("/nested-login", dependencies=[dependency])
    async def nested_login():
        response = await login.login(login.UserModel(password=config.WEB_SECRET_KEY))
        return json.loads(response.body)["status"]

    @app.get("/cancel", dependencies=[dependency])
    async def cancel():
        async def child():
            await release.wait()
            denied(utils.create_token)

        record["child"] = asyncio.create_task(child())
        entered.set()
        await asyncio.Event().wait()

    public_app = FastAPI()
    public_app.include_router(public["login"].route)
    public_app.get("/read", dependencies=[public["utils"].authentication()])(lambda: True)
    schema = app.openapi()["paths"]
    sign_in_schema = schema["/login"]["post"]
    assert not sign_in_schema.get("parameters")
    assert sign_in_schema["requestBody"]["content"]["application/json"]["schema"]["$ref"].endswith("/UserModel")
    params = schema["/read"]["get"]["parameters"]
    assert {(p["name"], p["in"], p["required"]) for p in params} == {
        ("token", "header", False), ("token_ck", "cookie", False)
    }

    # The transport and every credential in the fixture are local to this test.
    password = config.WEB_SECRET_KEY
    async def sign_in(value=None, **kwargs):
        return await request(app, "POST", "/login", form={} if value is None else {"password": value}, **kwargs)

    async def code(path="/read", *, fields=(), **kwargs):
        status, _, _ = await request(app, "GET", path, headers=fields, **kwargs)
        return status

    assert await code(path="/policy-only") == 200
    assert await code(path="/policy-only", fields=[("origin", "https://foreign.invalid")]) == 403
    wrong = await sign_in(secrets.token_urlsafe(48))
    assert wrong[0] == 200 and wrong[2]["status"] == -100 and b"set-cookie" not in wrong[1]
    status, headers, data = await sign_in(password, scheme="https", headers=[("origin", "https://localhost")])
    assert status == 200 and data["status"] == 0 and data["data"]["version"] == 1514
    assert headers[b"cache-control"] == b"no-store" and headers[b"referrer-policy"] == b"no-referrer"
    cookie = SimpleCookie(headers[b"set-cookie"].decode())["token_ck"]
    issued = data["data"]["token"]
    assert cookie.value == issued and cookie["httponly"] and cookie["secure"]
    assert cookie["samesite"].lower() == "strict" and cookie["path"] == "/" and cookie["max-age"] == "1800"
    session = ("token", issued)
    cookie = ("cookie", f"token_ck={issued}")
    assert await code() == 400
    assert await code(fields=[("token", expired)]) == 400
    assert await code(fields=[("token", password)]) == 400
    assert await code(fields=[("token", "invalid"), cookie]) == 400
    assert await code(fields=[session]) == 200 and await code(fields=[cookie]) == 200
    denied(utils.create_token)
    record["context"].run(denied, utils.create_token)
    reissued = record["reissued"]
    assert reissued != issued and await code(fields=[("token", reissued)]) == 200
    assert await code(fields=[("token", short_session)]) == 200
    short_reissued = record["reissued"]
    nested = await request(app, "POST", "/nested-login", headers=[session])
    assert nested[0] == 200 and nested[2] == 0
    try:
        await login.login(login.UserModel(password=password))
    except HTTPException as exc:
        assert exc.status_code == 403
    else:
        raise AssertionError("one-argument login requires a guarded request")


    candidate = Request({"type": "http", "method": "POST", "path": "/login", "headers": []})
    try:
        await login.login(login.UserModel(password=password), request=candidate)
    except TypeError:
        pass
    else:
        raise AssertionError("the public login takes only user")
    try:
        await login.route.routes[0].endpoint(user=login.UserModel(password=password), request=candidate)
    except HTTPException as exc:
        assert exc.status_code == 403
    else:
        raise AssertionError("HTTP adapter accepted a direct call")

    public["config"].WEB_SECRET_KEY = password
    status, _, _ = await request(public_app, "GET", "/read", headers=[session])
    assert status == 400
    foreign = ("origin", "https://foreign.invalid")
    assert (await sign_in(password, headers=[foreign, session]))[0] == 403
    assert await code(fields=[foreign, cookie]) == 403
    assert await code(fields=[foreign, session]) == 200
    assert await code(fields=[("origin", "https://trusted.invalid"), cookie]) == 200
    assert await code(fields=[("sec-fetch-site", "cross-site"), cookie]) == 403
    assert await code(fields=[("origin", "http://localhost"), foreign, cookie]) == 403
    assert await code(fields=[("host", "foreign.invalid"), session]) == 403

    waiting = asyncio.create_task(request(app, "GET", "/cancel", headers=[session]))
    await entered.wait()
    waiting.cancel()
    try:
        await waiting
    except asyncio.CancelledError:
        pass
    else:
        raise AssertionError("request cancellation did not propagate")
    release.set()
    await record["child"]

    # Runtime key rotation revokes a previously accepted session.
    config.WEB_SECRET_KEY = secrets.token_urlsafe(48)
    assert await code(fields=[session]) == 400
    config.WEB_SECRET_KEY = password
    assert await code(fields=[session]) == 400

    config.WEB_SECRET_KEY = ""
    # An unidentified mount may be a wildcard socket reached via 127.0.0.1.
    assert (await sign_in())[0] == 503
    assert await code(path="/policy-only") == 503
    app.state.requires_private_web_key = False
    assert await code(path="/policy-only") == 200
    assert await code(path="/policy-only", host="foreign.invalid") == 403
    assert await code() == 400
    assert (await sign_in(host="foreign.invalid"))[0] == 403
    assert (await sign_in(peer="192.0.2.1"))[0] == 403
    assert (await sign_in(headers=[("x-forwarded-for", "127.0.0.1")]))[0] == 403
    assert (await sign_in(headers=[foreign]))[0] == 403
    assert (await sign_in(server="0.0.0.0"))[0] == 503
    for flag in ("public_bind", "requires_private_web_key"):
        setattr(app.state, flag, True)
        assert (await sign_in())[0] == 503
        setattr(app.state, flag, False)
    status, _, data = await sign_in(host="[::1]", peer="::1", server="::1", headers=[("origin", "http://[::1]")])
    assert status == 200 and data["status"] == 0
    local_session = ("token", data["data"]["token"])
    assert await code(fields=[local_session]) == 200
    assert await code(fields=[local_session, foreign]) == 403
    assert await code(fields=[local_session], peer="192.0.2.1") == 403

    # A public listener stays public if the configuration is reloaded.
    public["config"].WEB_HOST = "localhost"
    for weak in ("", " SECRET_KEY ", "random_string_here", secrets.token_hex(4)):
        public["config"].WEB_SECRET_KEY = weak
        status, _, _ = await request(public_app, "POST", "/login", form={"password": weak})
        assert status == 503
    config.WEB_SECRET_KEY = secrets.token_urlsafe(48)
    assert await code(fields=[local_session]) == 400


asyncio.run(exercise())
