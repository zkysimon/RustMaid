import asyncio
import json
from pathlib import Path

from pagermaid import _bridge
from pagermaid.listener import listener
from pagermaid.web import api
from starlette.requests import Request


def scope(method, endpoint, token=KEY):
    request = Request({
        "type": "http", "method": method, "path": "/pagermaid/api/" + endpoint,
        "headers": [(b"host", b"localhost"), (b"token", token.encode())],
    })
    return api._management_request(request)


def phase(name):
    Path(DIALECT + ".phase").write_text(name, encoding="utf8")


def publish(output):
    pending = Path(DIALECT + ".pending")
    pending.write_text(json.dumps(output), encoding="utf8")
    pending.replace(DIALECT + ".done")


async def exercise():
    while not Path(DIALECT + ".start").exists():
        await asyncio.sleep(0.01)
    output = {}
    phase("checking the native credential")
    try:
        try:
            _bridge.wire.web_change({"view": "bot_update"})
        except TypeError:
            pass
        else:
            raise AssertionError("the wire accepted a dictionary as a matched request")
        for view in ("bot_update", "bot_restart", "set_remote_plugin_status"):
            try:
                _bridge.wire.web_view(view, {"unexpected": True}, {"host": "localhost", "token": KEY})
            except PermissionError:
                pass
            else:
                raise AssertionError("the wire accepted an unbound privileged view")
        try:
            await api.ignore_groups.clear_ignore_group()
        except PermissionError:
            pass
        else:
            raise AssertionError("unbound request accepted")
        with scope("POST", "clear_ignore_group", "wrong-secret"):
            try:
                await api.ignore_groups.clear_ignore_group()
            except Exception as error:
                assert "permission denied" in str(error).lower()
            else:
                raise AssertionError("invalid native credential accepted")
        try:
            await _bridge.wire.framework("query", "groups.clear", {})
        except Exception as error:
            assert "unknown framework query" in str(error)
        else:
            raise AssertionError("mutation accepted as a query")
        phase("serving the mounted management routes")
        from fastapi import FastAPI
        from httpx2 import ASGITransport, AsyncClient

        app = FastAPI()
        app.include_router(api.plugin_route, prefix="/pagermaid/api")
        app.include_router(api.bot_info_route, prefix="/pagermaid/api")
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://localhost", trust_env=False) as http:
            # This replay instance has no running account supervisor. Its genuine
            # restart request reaches the backend and returns its business error.
            restart = await http.post("/pagermaid/api/bot_restart", headers={"token": KEY})
            assert restart.status_code == 200 and restart.json()["status"] == -100, restart.text
            remote = await http.post("/pagermaid/api/set_remote_plugin_status",
                                     headers={"token": KEY}, json={"plugin":"fixture", "status":2})
            assert remote.status_code == 200 and remote.json()["status"] == 1, remote.text
            update = await http.post("/pagermaid/api/bot_update", headers={"token": "wrong-secret"})
            assert update.status_code == 403, update.text
        phase("reading the log")
        with scope("GET", "log"):
            log = await api.status.get_log(1)
            output["log"] = [line async for line in log.body_iterator]
        phase("saving the aliases")
        with scope("POST", "command_alias"):
            output["aliases"] = await api.command_alias.add_command_alias({
                "items": [{"command": "one", "alias": DIALECT}],
            })
        phase("reloading the local plugin")
        with scope("POST", "set_local_plugin_status"):
            output["plugin"] = await api.plugin.set_local_plugin_status({
                "plugin": "z", "status": DIALECT == "pyro",
            })
            # The toggle can retire this worker as soon as the receipt is released.
            publish(output)
    except BaseException as error:
        output["error"] = str(error)
        publish(output)


@listener(command=f"legacy_web_probe_{DIALECT}")
async def legacy_web_probe(message):
    global probe
    phase("scheduling the request")
    probe = asyncio.create_task(exercise())
