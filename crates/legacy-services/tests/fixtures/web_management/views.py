import asyncio
import inspect
from unittest.mock import AsyncMock

from starlette.requests import Request
from starlette.responses import StreamingResponse


def request(verb, endpoint):
    return Request({
        "type": "http", "method": verb, "path": "/pagermaid/api/" + endpoint,
        "headers": [(b"host", b"localhost"), (b"token", b"test-header"),
                    (b"origin", b"http://localhost"), (b"sec-fetch-site", b"same-origin"),
                    (b"cookie", b"unrelated=private; token_ck=test-cookie"),
                    (b"authorization", b"unrelated-secret")],
    })


async def check(api, wire, responses):
    post_alias = api.command_alias.add_command_alias
    ignore = api.ignore_groups.set_ignore_group_status
    clear = api.ignore_groups.clear_ignore_group
    toggle = api.plugin.set_local_plugin_status
    remove = api.plugin.remove_local_plugin
    remote = api.plugin.get_remote_plugins
    log = api.status.get_log
    for fn in [post_alias, ignore, toggle, remove]:
        assert inspect.iscoroutinefunction(fn)
        assert str(inspect.signature(fn)) == "(data: dict)"
    assert inspect.signature(log).parameters["num"].default == 100
    assert inspect.signature(log).parameters["num"].annotation == int | str

    wire.web_view = AsyncMock()
    forwarded = {"host": "localhost", "token": "test-header", "token_ck": "test-cookie",
                 "origin": "http://localhost", "sec_fetch_site": "same-origin"}
    for fn, endpoint, data, clean, case in [
        (post_alias, "command_alias", {"items":[{"command":"one","alias":"first","extra":"omit"}]}, {"items":[{"command":"one","alias":"first"}]}, "aliases_save"),
        (post_alias, "command_alias", {"items":[{"command":"missing-alias"}]}, {"items":[{"command":"missing-alias"}]}, "aliases_invalid"),
        (ignore, "set_ignore_group_status", {"id":-42,"status":True}, {"id":-42,"status":True}, "ignore"),
        (ignore, "set_ignore_group_status", {"id":"-42","status":False}, {"id":"-42","status":False}, "unignore"),
        (clear, "clear_ignore_group", None, {}, "clear"),
        (toggle, "set_local_plugin_status", {"plugin":"z","status":True}, {"plugin":"z","status":True}, "enable"),
        (toggle, "set_local_plugin_status", {"plugin":"z","status":False}, {"plugin":"z","status":False}, "disable"),
        (remove, "remove_local_plugin", {"plugin":"z"}, {"plugin":"z"}, "remove"),
        (remove, "remove_local_plugin", {"plugin":"z"}, {"plugin":"z"}, "remove_missing"),
        (toggle, "set_local_plugin_status", {"plugin":"z","status":True}, {"plugin":"z","status":True}, "toggle_missing"),
        (remote, "get_remote_plugins", None, None, "remote"),
    ]:
        wire.web_view.reset_mock()
        wire.web_view.return_value = {"receipt": 7, "value": responses[case]}
        method = "GET" if fn is remote else "POST"
        with api._management_request(request(method, endpoint)):
            args = [] if data is None else [dict(data, root="ignored", url="ignored", token="ignored")]
            pending = fn(*args)
            wire.web_view.assert_not_called()
            assert await pending == responses[case]
        wire.web_view.assert_awaited_once_with(fn.__name__, clean, forwarded)
        wire.finish_web_views.assert_called_with([7])

    wire.framework = AsyncMock()
    records = [dict(row, family="legacy", state="fixture") for row in responses["local"]["data"]["rows"]]
    wire.framework.return_value = list(reversed(records))
    assert await api.plugin.get_local_plugins() == responses["local"]
    wire.framework.assert_awaited_once_with("query", "plugins", {})

    wire.framework.return_value = {"one": "first"}
    assert await api.command_alias.get_command_alias() == responses["aliases"]
    assert await api.command_alias.test_command_alias("one  two") == responses["preview"]
    wire.framework.return_value = [{"id": -42, "title": "test", "status": True}]
    assert await api.ignore_groups.get_ignore_group_list() == responses["groups"]

    for args, count, case in [
        (["2"], 2, "log_tail"), ([], 100, "log_default"), (["abc"], 100, "log_invalid"),
        ([0], 0, "log_zero"), ([-1], -1, "log_skip"),
        ([10**100], 2**63 - 1, "log_zero"),
    ]:
        wire.web_view.reset_mock()
        wire.web_view.return_value = {"receipt": 8, "value": "".join(responses[case])}
        with api._management_request(request("GET", "log")):
            streaming = await log(*args)
        assert isinstance(streaming, StreamingResponse)
        assert [chunk async for chunk in streaming.body_iterator] == responses[case]
        wire.web_view.assert_awaited_once_with("get_log", count, forwarded)

    async def denied(pending):
        try:
            await pending
        except PermissionError:
            return
        raise AssertionError("missing request permission check")

    wire.web_view.reset_mock()
    await denied(clear())
    with api._management_request(request("GET", "clear_ignore_group")):
        await denied(clear())
    with api._management_request(request("POST", "remove_local_plugin")):
        await denied(clear())

    gate = asyncio.Event()
    async def child():
        await gate.wait()
        await denied(clear())
    with api._management_request(request("POST", "clear_ignore_group")):
        stale = asyncio.create_task(child())
    gate.set()
    await stale
    wire.web_view.assert_not_called()
