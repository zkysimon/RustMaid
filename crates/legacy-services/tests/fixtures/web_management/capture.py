"""Capture the two pinned handlers' actual replies without starting Telegram or a Web server."""
import argparse
import ast
import asyncio
import contextlib
import json
import os
import subprocess
import tempfile
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

from starlette.responses import StreamingResponse


REVISIONS = {
    "pyro": "35fff9bd735c0bc07f524133e19029cea6821058",
    "modify": "96b7e623bb036e7f193debd30c85d6c8b2a8aaf0",
}
FEED = "https://fixture.invalid/plugins/"


def definitions(repo, revision, file, names, **environment):
    source = subprocess.check_output(["git", "-C", repo, "show", f"{revision}:pagermaid/{file}.py"])
    tree = ast.parse(source)
    nodes = []
    for node in tree.body:
        if isinstance(node, ast.ImportFrom) and not node.module.startswith("pagermaid"):
            nodes.append(node)
        elif isinstance(node, ast.Import) and not any(alias.name.startswith("pagermaid") for alias in node.names):
            nodes.append(node)
        elif getattr(node, "name", None) in names:
            if file.startswith("web/api/"):
                node.decorator_list = []  # Run the handler body, without HTTP registration.
            nodes.append(node)
    tree.body = nodes
    exec(compile(tree, file, "exec"), environment)
    return SimpleNamespace(**environment)


@contextlib.contextmanager
def chdir(path):
    previous = Path.cwd()
    os.chdir(path)
    try:
        yield
    finally:
        os.chdir(previous)


async def capture(repo, revision):
    config = SimpleNamespace(alias_dict={}, GIT_SOURCE=FEED)
    reload_all = AsyncMock()
    sqlite = {}
    alias = definitions(repo, revision, "common/alias", {"Alias", "AliasManager"}, Config=config, reload_all=reload_all)
    sub = definitions(repo, revision, "utils/_sub", {"Sub"}, sqlite=sqlite).Sub("ignore_groups")
    cache = definitions(repo, revision, "common/cache", {"Cache", "cache"})
    plugins = definitions(
        repo, revision, "common/plugin",
        {"PluginManager", "PluginRemote", "PluginRemoteManager", "LocalPlugin", "RemotePlugin"},
        Config=config, sqlite=sqlite, plugins_path=Path("plugins"), cache=cache.cache, Message=object,
    )
    manager = plugins.PluginManager(plugins.PluginRemoteManager())
    manager.fetch_remote_url = AsyncMock(return_value=[
        dict(name="z", version=2.5, section="chat", maintainer="tester", size="1K", supported=True),
        dict(name="a", version=1, installed=1, section="chat", maintainer="tester", size="2K", supported=False, des="full", des_short="short"),
    ])
    aliases = definitions(repo, revision, "web/api/command_alias", {"add_command_alias", "get_command_alias", "test_command_alias"}, AliasManager=alias.AliasManager)
    groups = definitions(repo, revision, "web/api/ignore_groups", {"clear_ignore_group", "set_ignore_group_status", "get_ignore_group_list"}, ignore_groups_manager=sub, get_group_list=AsyncMock(return_value=[{"id": -42, "title": "test"}]))
    plugin = definitions(repo, revision, "web/api/plugin", {"get_local_plugins", "get_remote_plugins", "set_local_plugin_status", "remove_local_plugin"}, plugin_manager=manager, reload_all=reload_all)
    status = definitions(repo, revision, "web/api/status", {"get_log"})
    result = {}
    with tempfile.TemporaryDirectory() as directory, chdir(directory):
        Path("data").mkdir()
        Path("plugins").mkdir()
        Path("plugins/z.py.disabled").touch()
        Path("plugins/a.py").touch()
        Path("plugins/version.json").write_text('{"z":2.0}')
        manager.load_local_plugins()

        result["aliases_save"] = await aliases.add_command_alias({"items": [{"command": "one", "alias": "first"}]})
        result["aliases"] = await aliases.get_command_alias()
        result["preview"] = await aliases.test_command_alias("one  two")
        result["aliases_invalid"] = await aliases.add_command_alias({"items": [{"command": "missing-alias"}]})
        result["ignore"] = await groups.set_ignore_group_status({"id": -42, "status": True})
        result["groups"] = await groups.get_ignore_group_list()
        result["unignore"] = await groups.set_ignore_group_status({"id": -42, "status": False})
        result["clear"] = await groups.clear_ignore_group()
        result["local"] = await plugin.get_local_plugins()
        result["remote"] = await plugin.get_remote_plugins()
        manager.fetch_remote_url.assert_awaited_once_with(FEED)
        result["enable"] = await plugin.set_local_plugin_status({"plugin": "z", "status": True})
        result["disable"] = await plugin.set_local_plugin_status({"plugin": "z", "status": False})
        result["remove"] = await plugin.remove_local_plugin({"plugin": "z"})
        manager.load_local_plugins()
        result["toggle_missing"] = await plugin.set_local_plugin_status({"plugin": "z", "status": True})
        result["remove_missing"] = await plugin.remove_local_plugin({"plugin": "z"})
        Path("data/pagermaid.log.txt").write_bytes("first\r\nsecond\rlast".encode())
        for key, args in [("log_tail", ("2",)), ("log_default", ()), ("log_invalid", ("abc",)), ("log_zero", (0,)), ("log_skip", (-1,))]:
            reply = await status.get_log(*args)
            assert isinstance(reply, StreamingResponse)
            result[key] = [chunk async for chunk in reply.body_iterator]
    return result


def main():
    parser = argparse.ArgumentParser()
    for dialect in REVISIONS:
        parser.add_argument("--" + dialect, type=Path, required=True)
    parser.add_argument("--output", type=Path, default=Path(__file__).with_name("responses.json"))
    args = parser.parse_args()
    samples = {dialect: asyncio.run(capture(getattr(args, dialect), revision)) for dialect, revision in REVISIONS.items()}
    assert samples["pyro"] == samples["modify"]
    args.output.write_text(json.dumps({"revisions": REVISIONS, "responses": samples["pyro"]}, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
