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


async def exercise():
    while not Path(DIALECT + ".start").exists():
        await asyncio.sleep(0.01)
    output = {}
    try:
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
        with scope("GET", "log"):
            log = await api.status.get_log(1)
            output["log"] = [line async for line in log.body_iterator]
        with scope("POST", "command_alias"):
            output["aliases"] = await api.command_alias.add_command_alias({
                "items": [{"command": "one", "alias": DIALECT}],
            })
        with scope("POST", "set_local_plugin_status"):
            output["plugin"] = await api.plugin.set_local_plugin_status({
                "plugin": "z", "status": DIALECT == "pyro",
            })
    except BaseException as error:
        output["error"] = str(error)
    Path(DIALECT + ".done").write_text(json.dumps(output), encoding="utf8")


@listener(command="legacy_web_probe")
async def legacy_web_probe(message):
    global probe
    probe = asyncio.create_task(exercise())
