"""Exercise the plugin-scoped modules with real AMIS and in-process ASGI."""
import contextvars
import inspect
import secrets
import sys
from concurrent.futures import ThreadPoolExecutor
from unittest.mock import patch

import amis
import httpx2
from fastapi import APIRouter, FastAPI, Request

# Resolve the lazy routers after a plugin changes a public view. Transport
# authorization must still run using the original installed typed handler.
original_alias = pyro.api.command_alias.add_command_alias
async def replacement(data: dict):
    raise AssertionError("a plugin replacement became a native authorization check")
pyro.api.command_alias.add_command_alias = replacement
assert isinstance(pyro.api.base_api_router, APIRouter)

for modules in (pyro_views, modify_views):
    web_modules = {name: obj for name, obj in modules.items()
                   if name == "pagermaid" or name == "pagermaid.web" or name.startswith("pagermaid.web.")}
    with patch.dict(sys.modules, web_modules):
        from pagermaid.web import Config, Web
        from pagermaid.web.api import base_api_router, help_route
        from pagermaid.web.api.login import UserModel, login
        from pagermaid.web.api.bot_info import bot_restart, bot_update
        from pagermaid.web.api.plugin import set_remote_plugin_status
        params = inspect.signature(login).parameters
        assert list(params) == ["user"] and params["user"].annotation is UserModel
        for fn, shape in ((bot_restart, "()"), (bot_update, "()"), (set_remote_plugin_status, "(data: dict)")):
            assert inspect.iscoroutinefunction(fn) and str(inspect.signature(fn)) == shape
            assert getattr(modules[fn.__module__], fn.__name__) is fn
        from pagermaid.web.api.web_login_passkey import html_route
        from pagermaid.web.pages.main import admin_app
        assert Web is modules["pagermaid.web"].Web and Config is modules["pagermaid.config"].Config
        assert help_route is modules["pagermaid.web.api.help"].route
        assert html_route is modules["pagermaid.web.api"].web_login_passkey_html_route
        assert isinstance(base_api_router, APIRouter) and isinstance(admin_app, amis.App)
pyro.api.command_alias.add_command_alias = original_alias

web = pyro
api = web.api
pages = web.pages
assert web.Config is modify.Config
assert web.Web is modify.Web and web.web is modify.web
assert isinstance(web.web.app, FastAPI) and inspect.iscoroutinefunction(web.Web.start)
assert isinstance(pages.admin_app, amis.App) and pages.admin_app is modify.pages.main.admin_app
assert pages.login_page is pages.login.login_page and isinstance(pages.blank_page, amis.Page)
assert isinstance(pages.login.login_api, amis.AmisAPI) and isinstance(pages.home_page.status, amis.Service)
assert isinstance(pages.login.login_form.body[0], amis.InputPassword)
assert isinstance(pages.command_alias.main_form.body[0].form, amis.Form)
assert str(inspect.signature(pages._actions.status_change)) == "(url: str, identity: dict[str, str]) -> dict"
for leaf in ("help", "home_page", "command_alias", "ignore_groups", "plugin_local_manage", "plugin_remote_manage"):
    assert isinstance(getattr(pages, leaf).page, amis.PageSchema)
for leaf in ("ignore_groups", "plugin_local_manage", "plugin_remote_manage"):
    assert isinstance(getattr(pages, leaf).card, amis.Card)
    assert isinstance(getattr(pages, leaf).cards_curd, amis.CardsCRUD)
assert pages.main.command_alias_page is pages.command_alias.page
schema = pages.admin_app.render()
assert "/pagermaid/api/help" in schema and "run_sh" not in schema and "run_eval" not in schema
assert "/pagermaid/api/login" in pages.login_page.render()
for leaf in ("plugin", "bot_info", "status", "login", "command_alias", "help",
             "ignore_groups", "web_login", "web_login_passkey"):
    route = getattr(api, leaf + "_route")
    assert isinstance(route, APIRouter) and route is getattr(api, leaf).route
    assert route is getattr(modify.api, leaf + "_route")
for leaf in ("web_login", "web_login_passkey"):
    assert getattr(api, leaf + "_html_route") is getattr(api, leaf).html_route
assert api.base_api_router is modify.api.base_api_router


async def exercise():
    key = secrets.token_urlsafe(48)
    web.Config.WEB_SECRET_KEY = key
    web.Config.WEB_ENABLE = False
    instance = web.Web()
    assert await instance.start() is None
    instance.stop()
    assert instance.shutdown_event.is_set() and instance.web_server is None
    web.Config.WEB_ENABLE = True
    wire.web_start.assert_not_called()
    wire.web_stop.assert_not_called()
    wire.web_start.return_value = None
    assert await instance.start() is None
    wire.web_start.assert_called_once_with()
    instance.shutdown_event.clear()
    wire.web_stop.side_effect = PermissionError("inactive worker")
    try:
        instance.stop()
    except PermissionError:
        assert not instance.shutdown_event.is_set()
    else:
        raise AssertionError("failed stop was reported as successful")
    wire.web_stop.side_effect = None
    assert instance.stop() is None and instance.shutdown_event.is_set()
    wire.web_stop.assert_called_with()
    web.Config.WEB_ENABLE = False
    instance = web.Web()
    with ThreadPoolExecutor(max_workers=2) as threads:
        for result in (threads.submit(instance.init_web), threads.submit(instance.init_web)):
            result.result()
    count = len(instance.app.routes)
    once = web.Web()
    once.init_web()
    assert count == len(once.app.routes)
    instance.init_web()
    assert len(instance.app.routes) == count

    direct = FastAPI()
    @api.login_route.post("/rotate-before-login")
    async def rotate_before_login():
        web.Config.WEB_SECRET_KEY = ""
        return await api.login.login(api.login.UserModel())

    direct.include_router(api.login_route)
    direct.include_router(api.help_route, prefix="/mounted")
    direct.include_router(api.plugin_route, prefix="/different")
    direct.include_router(api.bot_info_route, prefix="/different")
    direct.include_router(api.web_login_passkey_html_route, prefix="/mounted")
    @api.base_api_router.get("/extension")
    async def extension():
        return {"ok": True}
    direct.include_router(api.base_api_router)
    mutation = direct.openapi()["paths"]["/pagermaid/api/command_alias"]["post"]
    assert {(p["name"], p["in"]) for p in mutation["parameters"]} == {("token", "header"), ("token_ck", "cookie")}
    assert "application/json" in mutation["requestBody"]["content"]
    wire.framework.return_value = [{"command": "ping", "description": "reply"}]
    native_token = secrets.token_urlsafe(48)
    receipt = 0
    def native_view(view, data, headers):
        nonlocal receipt
        if (headers.get("token") or headers.get("token_ck")) != native_token:
            raise RuntimeError("Web management permission denied")
        receipt += 1
        value = "native fixture log\n" if view == "get_log" else {"status": 0, "fixture_view": view}
        return {"receipt": receipt, "value": value}
    wire.web_view.side_effect = native_view
    changes = []
    def native_change(change):
        try:
            unpack_change(object(), change)
        except PermissionError:
            pass
        else:
            raise AssertionError("another worker accepted the change")
        name, data, headers = unpack_change(wire, change)
        try:
            unpack_change(wire, change)
        except PermissionError:
            pass
        else:
            raise AssertionError("the request could be replayed")
        changes.append((name, data, dict(headers)))
        return native_view(name, data, headers)
    wire.web_change.side_effect = native_change
    transport = httpx2.ASGITransport(app=direct, client=("127.0.0.1", 1234))
    async with httpx2.AsyncClient(transport=transport, base_url="http://127.0.0.1") as http:
        protected = ["/mounted/help", "/mounted/web_login_passkey", "/pagermaid/api/help", "/pagermaid/api/extension"]
        for path in protected:
            assert (await http.get(path)).status_code in {400, 401, 403}
        wire.framework.assert_not_called()
        aliases = {"items": [{"command": "one", "alias": "two"}]}
        save = "/pagermaid/api/command_alias"
        assert (await http.post(save, json=aliases)).status_code == 403
        wire.web_view.assert_not_called()
        native = {"token": native_token}
        alias_saved = await http.post(save, headers=native, json=aliases)
        assert alias_saved.status_code == 200 and alias_saved.json()["fixture_view"] == "add_command_alias"
        view, data, original_headers = wire.web_view.call_args.args
        assert (view, data, original_headers["token"]) == ("add_command_alias", aliases, native_token)
        wire.finish_web_views.assert_called_with([receipt])
        log = await http.get("/pagermaid/api/log?num=4", headers=native)
        assert log.text == "native fixture log\n" and log.headers["cache-control"] == "no-store"
        assertion = {"type": "public-key", "id": "fixture", "rawId": "Zg==",
                     "response": dict.fromkeys(("authenticatorData", "clientDataJSON", "signature", "userHandle"), "Zg==")}
        cases = [
            ("GET", "get_remote_plugins", "get_remote_plugins", None),
            ("POST", "bot_restart", "bot_restart", None),
            ("POST", "bot_update", "bot_update", {}),
            ("POST", "set_remote_plugin_status", "set_remote_plugin_status", {"plugin":"fixture", "status":1, "url":"ignored"}),
            ("POST", "set_local_plugin_status", "set_local_plugin_status", {"plugin":"fixture", "status":1}),
            ("POST", "remove_local_plugin", "remove_local_plugin", {"plugin":"fixture"}),
            ("POST", "set_ignore_group_status", "set_ignore_group_status", {"id":-42, "status":1}),
            ("POST", "clear_ignore_group", "clear_ignore_group", None),
            ("GET", "web_login", "web_login_qrcode", None),
            ("POST", "web_login", "web_login_password", {"password":"fixture"}),
            ("GET", "web_login_passkey", "get_passkey_parameters", None),
            ("POST", "web_login_passkey", "verify_passkey", assertion),
            ("POST", "web_login_passkey_2fa", "verify_2fa", {"password":"fixture"}),
        ]
        for method, path, name, body in cases:
            args = {"json": body} if body is not None else {}
            answer = await http.request(method, "/pagermaid/api/" + path, headers=native, **args)
            assert answer.status_code == 200 and answer.json()["fixture_view"] == name, (name, answer.text)
            wire.finish_web_views.assert_called_with([receipt])
        forwarded = {"host":"127.0.0.1", "token":native_token}
        assert changes == [
            ("bot_restart", {}, forwarded),
            ("bot_update", {}, forwarded),
            ("set_remote_plugin_status", {"plugin":"fixture", "status":1}, forwarded),
        ]
        for name, arg in (("bot_restart", None), ("bot_update", None),
                          ("set_remote_plugin_status", {"plugin": "fixture", "status": False})):
            fn = getattr(api.plugin if arg is not None else api.bot_info, name)
            path = "/pagermaid/api/" + name
            candidate = Request({"type":"http", "method":"POST", "path":path,
                                 "headers":[(b"host", b"localhost"), (b"token", native_token.encode())]})
            with api._management_request(candidate):
                try:
                    await fn(*([] if arg is None else [arg]))
                except PermissionError:
                    pass
                else:
                    raise AssertionError("a directly constructed request authorized " + name)
            assert (await http.get(path, headers=native)).status_code == 405
            assert (await http.post("/different/" + name, headers=native, json=arg)).status_code == 403
            assert (await http.post(path, json=arg)).status_code == 403
            foreign = {"origin": "https://foreign.invalid", "cookie": "token_ck=" + native_token}
            assert (await http.post(path, headers=foreign, json=arg)).status_code == 403
        assert (await http.post("/pagermaid/api/bot_update", headers=native, json={"url":"invalid"})).status_code == 403
        original = api.plugin.set_remote_plugin_status
        async def different_plugin(data: dict):
            return await original(dict(data, plugin="other"))
        direct.dependency_overrides[original] = different_plugin
        try:
            changed = await http.post("/pagermaid/api/set_remote_plugin_status", headers=native,
                                      json={"plugin":"fixture", "status":True})
            assert changed.status_code == 403
        finally:
            del direct.dependency_overrides[original]
        assert wire.web_change.call_count == 3
        held = {}
        def refuse_change(change):
            held.update(change=change, context=contextvars.copy_context())
            raise RuntimeError("Web management permission denied")
        wire.web_change.side_effect = refuse_change
        refused = await http.post("/pagermaid/api/bot_update", headers=native)
        assert refused.status_code == 403
        try:
            held["context"].run(unpack_change, wire, held["change"])
        except PermissionError:
            pass
        else:
            raise AssertionError("an unused change survived its HTTP request")
        wire.web_change.side_effect = native_change
        # A cookie stays a cookie. Unrelated headers and cookies stay in ASGI.
        cookie_only = {"cookie": "unrelated=unshared; token_ck=" + native_token}
        assert (await http.get("/pagermaid/api/get_remote_plugins", headers=cookie_only)).status_code == 200
        assert wire.web_view.call_args.args[2] == {"host":"127.0.0.1", "token_ck":native_token}
        calls = wire.web_view.call_count
        bad = await http.post("/pagermaid/api/web_login", json={"password":["fixture-not-for-errors"]}, headers=native)
        assert bad.status_code == 422 and "fixture-not-for-errors" not in bad.text
        duplicate = [("token",native_token), ("token","invalid")]
        assert (await http.get("/pagermaid/api/get_remote_plugins", headers=duplicate)).status_code == 403
        assert (await http.get("/different/get_remote_plugins", headers=native)).status_code == 403
        assert (await http.get("/mounted/help", headers=native)).status_code in {400,401,403}
        assert wire.web_view.call_count == calls
        cookie = {"cookie": "token_ck=" + native_token, "origin": "https://foreign.invalid"}
        assert (await http.post(save, headers=cookie, json=aliases)).status_code == 403
        assert wire.web_view.call_count == calls
        malformed = await http.post("/login", json={"password": ["fixture-sensitive-input"]})
        assert malformed.status_code == 422 and "fixture-sensitive-input" not in malformed.text
        assert (await http.post("/login", json={"password": "incorrect"})).json()["status"] != 0
        signed = await http.post("/pagermaid/api/login", json={"password": key})
        assert signed.json()["status"] == 0
        # A worker session alone cannot supply the parent's native credential.
        assert (await http.post(save, json=aliases)).status_code == 403
        for path in ("/mounted/help", "/pagermaid/api/help"):
            read = await http.get(path)
            assert read.json()["data"]["rows"][0]["command"] == "ping"
            assert read.headers["cache-control"] == "no-store"
        assert (await http.get(protected[1])).headers["content-type"].startswith("text/html")
        assert (await http.get("/pagermaid/api/extension")).json() == {"ok": True}
        assert (await http.get("/mounted/help", headers={"origin": "https://foreign.invalid"})).status_code == 403
        for name in ("run_cmd", "run_sh", "run_eval"):
            for method in ("GET", "POST"):
                assert (await http.request(method, "/pagermaid/api/" + name, headers=native)).status_code == 404
        for name in ("bot_restart", "bot_update", "set_remote_plugin_status"):
            body = {"plugin":"fixture", "status":False} if name == "set_remote_plugin_status" else {}
            assert (await http.post("/pagermaid/api/" + name, json=body)).status_code == 403
        assert (await http.post("/rotate-before-login")).status_code == 400
        # ASGI reports the per-connection destination even on a wildcard listener.
        # A loopback-looking scope cannot establish the underlying socket's bind.
        calls = wire.framework.call_count
        web.Config.WEB_SECRET_KEY = "secret_key"
        for path in protected:
            assert (await http.get(path)).status_code == 503
        assert (await http.post("/login", json={"password": "secret_key"})).status_code == 503
        assert wire.framework.call_count == calls
        # A trusted host may declare the real listener's loopback bind. The
        # same policy still checks the connection and refuses proxy traffic.
        direct.state.requires_private_web_key = False
        web.Config.WEB_SECRET_KEY = ""
        local_session = await http.post("/login", json={})
        assert local_session.json()["status"] == 0
        assert (await http.get("/mounted/help")).status_code == 200
        assert (await http.get("/mounted/help", headers={"x-forwarded-for":"127.0.0.1"})).status_code == 403
    web.Config.WEB_SECRET_KEY = key
    async with httpx2.AsyncClient(transport=httpx2.ASGITransport(app=instance.app),
                                 base_url="http://127.0.0.1") as http:
        assert (await http.get("/")).headers["location"] == "/admin"
        page = await http.get("/login")
        assert page.status_code == 200 and "/pagermaid/assets/login.js" in page.text
        assert (await http.get("/pagermaid/assets/login.js")).status_code == 200


loop.run_until_complete(exercise())
