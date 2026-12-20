"""Both official feeds pass through the deployed chat and web manager, entirely offline."""

import asyncio
import importlib
import json
import os
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from pyrogram.enums import ParseMode

from tests.commands.offline import CommandEnvironment, event

ROOT = Path(__file__).resolve().parents[2]
PYRO = "https://v2.xtaolabs.com/"
MODIFY = "https://v1.xtaolabs.com/"


def row(name, version=1):
    return {
        "name": name,
        "version": version,
        "section": "chat",
        "maintainer": "tester",
        "size": "1 KB",
        "supported": True,
        "des": "fixture",
    }


def read_json(path):
    return json.loads(Path(path).read_text("utf-8"))


class UnifiedCatalog(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(tmp.name)
        Path("plugins").mkdir()
        Path("data").mkdir()
        self.env = CommandEnvironment(ROOT, "pyro")
        self.env.__enter__()
        self.addCleanup(self.env.__exit__, None, None, None)
        self.env.config.GIT_SOURCE = PYRO
        self.env.config.PLUGIN_DIALECTS = {}
        self.env.module("pagermaid.services", sqlite={})
        self.env.module(
            "pagermaid.dependence", client=Mock(get=AsyncMock(side_effect=self.get))
        )
        sys.modules["pagermaid.utils"].logs = Mock()
        sys.modules["pagermaid.static"].working_dir = tmp.name
        sys.modules["pagermaid.modules"].plugin_list = []
        sys.modules["pagermaid"].modules = sys.modules["pagermaid.modules"]
        self.catalog = importlib.import_module("pagermaid.common.plugin")
        self.manager = self.catalog.plugin_manager
        self.remotes = self.catalog.plugin_remote_manager
        self.apt = importlib.import_module("pagermaid.modules.plugin")
        self.sources = {
            PYRO: [row("same", 9), row("only_pyro")],
            MODIFY: [row("same", 1), row("only_modify")],
        }
        self.requests = []

    async def get(self, url):
        self.requests.append(url)
        for source, entries in self.sources.items():
            if not url.startswith(source):
                continue
            path = url.removeprefix(source)
            if path == "list.json":
                return Mock(json=Mock(return_value={"list": entries}))
            return SimpleNamespace(status_code=200, text=f"# {url}\n")
        raise OSError("offline")

    async def test_catalog_coexistence_qualified_selection_and_web_identity(self):
        self.sources[PYRO].extend([row("same", 999), row("../outside"), {}])
        plugins = await self.manager.load_remote_plugins()
        self.assertEqual(self.requests, [PYRO + "list.json", MODIFY + "list.json"])
        self.assertEqual(
            [p.model_dump()["name"] for p in plugins],
            ["pyro:same", "only_pyro", "modify:same", "only_modify"],
        )
        self.assertIs(self.manager.get_remote_plugin("same"), plugins[0])
        self.assertEqual(plugins[0].version, 9)
        self.assertIs(self.manager.get_remote_plugin("modify:only_modify"), plugins[3])
        self.assertIs(await self.manager.load_remote_plugins(), plugins)
        self.assertFalse(await self.manager.install_remote_plugin("../outside"))
        self.assertTrue(await self.manager.install_remote_plugin("same"))
        self.assertEqual(read_json("data/plugin_dialects.json"), {"same": "pyro"})
        self.assertTrue(
            await self.manager.install_remote_plugin(plugins[2].model_dump()["name"])
        )
        self.assertEqual(read_json("data/plugin_dialects.json"), {"same": "modify"})
        self.assertEqual(read_json("plugins/version.json"), {"same": 1})
        self.assertEqual(
            Path("plugins/same.py").read_text(), f"# {MODIFY}same/main.py\n"
        )
        plugins = await self.manager.load_remote_plugins()
        self.assertEqual([p.catalog_name for p in plugins if p.status], ["modify:same"])
        self.assertFalse(self.manager.remove_plugin("pyro:same"))
        self.assertTrue(self.manager.remove_plugin("modify:same"))
        self.assertFalse(Path("plugins/same.py").exists())
        for path in (
            "data/plugin_dialects.json",
            "data/plugin_catalog_sources.json",
            "plugins/version.json",
        ):
            self.assertEqual(read_json(path), {})

    async def test_updates_retain_installed_source_even_when_higher_version_is_available_elsewhere(
        self,
    ):
        await self.manager.load_remote_plugins()
        self.assertTrue(await self.manager.install_remote_plugin("modify:same"))
        manager = self.catalog.PluginManager(self.remotes)
        manager.load_local_plugins()
        await manager.load_remote_plugins()
        self.assertEqual(manager.get_remote_plugin("same").remote_source, MODIFY)
        self.assertFalse(manager.plugin_need_update("same"))
        self.sources[MODIFY][0]["version"] = 2
        await manager.load_remote_plugins(enable_cache=False)
        self.assertEqual(
            [p.qualified_name for p in await manager.update_all_remote_plugin()],
            ["modify:same"],
        )
        self.assertEqual(read_json("plugins/version.json"), {"same": 2})
        del self.sources[MODIFY]
        await manager.load_remote_plugins(enable_cache=False)
        self.assertIsNone(manager.get_remote_plugin("same"))
        self.assertEqual(await manager.update_all_remote_plugin(), [])
        self.assertEqual(self.requests.count(PYRO + "same/main.py"), 0)

    async def test_explicit_dialect_overrides_and_manual_installs(self):
        Path("data/plugin_dialects.json").write_text(
            '{"only_modify":"pyro","unrelated":"modify"}', "utf-8"
        )
        self.env.config.PLUGIN_DIALECTS["only_pyro"] = "modify"
        await self.manager.load_remote_plugins()
        self.assertTrue(await self.manager.install_remote_plugin("only_modify"))
        self.assertTrue(await self.manager.install_remote_plugin("only_pyro"))
        self.assertEqual(
            read_json("data/plugin_dialects.json"),
            {
                "unrelated": "modify",
                "only_modify": "pyro",
                "only_pyro": "modify",
            },
        )
        self.assertEqual(
            self.manager.get_remote_plugin("only_modify").dialect, "modify"
        )
        self.assertEqual(self.manager.get_remote_plugin("only_pyro").dialect, "pyro")
        download = Path("only_pyro.py")
        download.write_text("# a private replacement", "utf-8")
        self.manager.install_attachment(download, "pyro")
        self.assertNotIn("only_pyro", read_json("plugins/version.json"))
        self.assertNotIn(
            "url", read_json("data/plugin_catalog_sources.json")["only_pyro"]
        )
        self.assertEqual(read_json("data/plugin_dialects.json")["only_pyro"], "modify")
        self.assertFalse(download.exists())

    async def test_source_migration_and_custom_mirrors(self):
        self.env.config.GIT_SOURCE = MODIFY.rstrip("/")
        await self.manager.load_remote_plugins()
        self.assertEqual(self.manager.get_remote_plugin("same").dialect, "modify")
        self.assertEqual(self.requests, [MODIFY + "list.json", PYRO + "list.json"])
        legacy = "https://gitlab.com/Xtao-Labs/PagerMaid_Plugins/-/raw/v2/"
        github = "https://mirror.invalid/TeamPGM/PagerMaid_Plugins/master/"
        self.env.config.GIT_SOURCE = legacy
        self.sources[legacy] = [row("same", 3)]
        self.remotes.add_remote(github)
        self.sources[github] = [row("custom")]
        await self.manager.load_remote_plugins()
        self.assertEqual(
            self.manager.get_remote_plugin("pyro:same").remote_source, legacy
        )
        self.assertEqual(self.manager.get_remote_plugin("custom").dialect, "modify")
        self.assertTrue(await self.manager.install_remote_plugin("custom"))
        self.assertEqual(read_json("data/plugin_dialects.json")["custom"], "modify")
        # A custom URL can explicitly identify either dialect via its mirror slot.
        self.env.config.PLUGIN_SOURCES = {
            "pyro": PYRO,
            "modify": "https://mirror.invalid/catalog/",
        }
        self.env.config.GIT_SOURCE = PYRO
        self.sources[self.env.config.PLUGIN_SOURCES["modify"]] = [row("opaque")]
        await self.manager.load_remote_plugins()
        self.assertEqual(self.manager.get_remote_plugin("opaque").dialect, "modify")

    async def test_pre_merge_versions_and_generic_custom_feeds(self):
        # Version 1.5.14 stored only a bare name, even for a disabled plugin.
        Path("plugins/same.py.disabled").write_text(
            "from telethon import events", "utf-8"
        )
        Path("plugins/version.json").write_text('{"same":"0.5"}', "utf-8")
        self.manager.load_local_plugins()
        await self.manager.load_remote_plugins()
        self.assertEqual(self.manager.get_remote_plugin("same").dialect, "modify")
        self.assertTrue(await self.manager.update_remote_plugin("same"))
        self.assertEqual(read_json("data/plugin_dialects.json")["same"], "modify")
        custom = "https://custom.invalid/"
        self.sources[custom] = [row("third_party")]
        message = event(parameter=["add", custom, "modify"])
        await self.apt.apt_source(message)
        self.assertEqual(
            self.manager.get_remote_plugin("third_party").dialect, "modify"
        )
        self.assertTrue(await self.manager.install_remote_plugin("third_party"))
        self.assertEqual(
            read_json("data/plugin_dialects.json")["third_party"], "modify"
        )

    async def test_old_pyro_git_rewrite_keeps_both_raw_urls(self):
        import yaml

        from pagermaid._settings import _resolve

        raw = yaml.safe_load((ROOT / "config.gen.yml").read_text("utf-8"))
        raw.update(api_id=12345, api_hash="00" * 16)
        original = "https://proxy.invalid/TeamPGM/PagerMaid_Plugins/branch/"
        effective = original.replace("Plugins/", "Plugins_Pyro/")
        raw["git_ssh"] = "https://github.com/TeamPGM/PagerMaid-Pyro.git"
        migrated = _resolve(raw, {"PGM_GIT_SOURCE": original}, pyro=True)
        self.assertEqual(migrated["GIT_SOURCE"], effective)
        self.assertEqual(migrated["PLUGIN_MIGRATED_SOURCE"], original)
        for key in ("GIT_SOURCE", "PLUGIN_MIGRATED_SOURCE", "PLUGIN_SOURCES"):
            setattr(self.env.config, key, migrated[key])
        self.sources[original] = self.sources[effective] = [row("shared")]
        await self.manager.load_remote_plugins()
        self.assertEqual(
            self.manager.get_remote_plugin("pyro:shared").remote_source, effective
        )
        self.assertEqual(
            self.manager.get_remote_plugin("modify:shared").remote_source, original
        )
        raw["git_ssh"] = "https://github.com/TeamPGM/PagerMaid-Modify.git"
        kept = _resolve(raw, {"PGM_GIT_SOURCE": original}, pyro=True)
        self.assertEqual(kept["GIT_SOURCE"], original)
        self.assertIsNone(kept["PLUGIN_MIGRATED_SOURCE"])

    async def test_attachment_replacement_reclassifies_only_automatic_dialects(self):
        await self.manager.load_remote_plugins()
        await self.manager.install_remote_plugin("pyro:same")
        source = Path("same.py")
        source.write_text("from telethon import events", "utf-8")
        self.manager.install_attachment(source, "pyro")
        self.assertEqual(read_json("data/plugin_dialects.json"), {"same": "modify"})
        source.write_text("from pyrogram import filters", "utf-8")
        self.manager.install_attachment(source, "modify")
        self.assertEqual(read_json("data/plugin_dialects.json"), {"same": "pyro"})
        Path("data/plugin_dialects.json").write_text('{"same":"modify"}', "utf-8")
        source.write_text("from pyrogram import filters", "utf-8")
        self.manager.install_attachment(source, "pyro")
        self.assertEqual(read_json("data/plugin_dialects.json"), {"same": "modify"})

    async def test_chat_search_install_update_and_export_use_the_catalog_identity(self):
        message = event(parameter=["search", "same"], text="-apt search same")
        await self.apt.plugin_search(message)
        listing = message.edit.await_args.args[0]
        self.assertIn("pyro:same", listing)
        self.assertIn("modify:same", listing)
        message.parameter = ["install", "modify:same"]
        await self.apt.plugin_install(message)
        self.assertEqual(read_json("data/plugin_dialects.json")["same"], "modify")
        message.parameter = ["install", "pyro:same"]
        await self.apt.plugin_install(message)
        self.assertEqual(read_json("data/plugin_dialects.json")["same"], "pyro")
        message.parameter = ["export"]
        await self.apt.plugin_export(message)
        message.edit.assert_awaited_with(
            "-apt install pyro:same", parse_mode=ParseMode.DISABLED
        )

    async def test_list_and_export_examples_use_current_prefix_and_apt_alias(self):
        import yaml
        from pyrogram.parser import Parser

        from pagermaid_compat import prefixes

        language = yaml.safe_load(
            (ROOT / "languages/built-in/en.yml").read_text("utf-8")
        )
        self.env.config.alias_dict["apt"] = "packages"
        with (
            patch.multiple(prefixes, _store={}, _live=None, _needs_repair=False),
            patch.object(self.apt, "lang", language.__getitem__),
        ):
            await prefixes.update("set", ["`<&"])
            msg = event(text="`<&packages list", parameter=["list"])
            await self.apt.plugin_list(msg)
            show = msg.edit.await_args
            page = await Parser(None).parse(show.args[0], show.kwargs["parse_mode"])
            self.assertIn("`<&packages list 1", page["message"])
            self.assertIn("modify:same", page["message"])

            await self.manager.install_remote_plugin("modify:same")
            msg.text, msg.parameter = "`<&packages export", ["export"]
            await self.apt.plugin_export(msg)
            msg.edit.assert_awaited_with(
                "`<&packages install modify:same", parse_mode=ParseMode.DISABLED
            )

    async def test_legacy_flat_layout_and_failed_replacement(self):
        self.sources[MODIFY].append(row("old flat#1"))
        await self.manager.load_remote_plugins()
        get = self.catalog.client.get
        get.reset_mock()
        get.side_effect = [
            SimpleNamespace(status_code=404),
            SimpleNamespace(status_code=200, text="# flat"),
        ]
        self.assertTrue(await self.manager.install_remote_plugin("modify:old flat#1"))
        self.assertEqual(
            [c.args[0] for c in get.await_args_list],
            [
                MODIFY + "old%20flat%231/main.py",
                MODIFY + "old%20flat%231.py",
            ],
        )
        self.assertTrue(self.manager.disable_plugin("old flat#1"))
        before = {p: p.read_bytes() for p in Path().rglob("*") if p.is_file()}
        get.side_effect = [SimpleNamespace(status_code=503)]
        self.assertFalse(await self.manager.install_remote_plugin("modify:old flat#1"))
        self.assertEqual(
            {p: p.read_bytes() for p in Path().rglob("*") if p.is_file()}, before
        )

    async def test_exported_file_helpers_update_the_same_manifests(self):
        source = Path("manual.py.disabled")
        source.write_text("from telethon import events", "utf-8")
        self.apt.move_plugin(source)
        local = self.manager.get_local_plugin("manual")
        self.assertFalse(local.status)
        self.assertEqual(local.disabled_path.read_text(), "from telethon import events")
        self.assertEqual(read_json("data/plugin_dialects.json"), {"manual": "modify"})
        local.remove()
        self.assertFalse(local.disabled_path.exists())
        self.assertEqual(read_json("data/plugin_dialects.json"), {})
        self.assertEqual(read_json("data/plugin_catalog_sources.json"), {})

    async def test_partial_write_failure_restores_code_versions_and_dialect(self):
        await self.manager.load_remote_plugins()
        await self.manager.install_remote_plugin("pyro:same")
        self.manager.disable_plugin("same")
        before = {p: p.read_bytes() for p in Path().rglob("*") if p.is_file()}
        replace = os.replace

        def fail_dialect_update(src, dst):
            if dst == Path("data/plugin_dialects.json"):
                raise OSError("simulated metadata write error")
            return replace(src, dst)

        with patch.object(self.catalog.os, "replace", side_effect=fail_dialect_update):
            with self.assertRaises(OSError):
                await self.manager.install_remote_plugin("modify:same")
            with self.assertRaises(OSError):
                self.manager.remove_plugin("same")
        after = {p: p.read_bytes() for p in Path().rglob("*") if p.is_file()}
        self.assertEqual(after, before)
        self.assertEqual(self.manager.get_local_version("same"), 9)
        self.assertFalse(self.manager.get_local_plugin("pyro:same").status)
        self.assertIsNone(self.manager.get_local_plugin("modify:same"))

    async def test_uninstall_during_download_does_not_resurrect_a_plugin(self):
        await self.manager.load_remote_plugins()
        await self.manager.install_remote_plugin("modify:same")
        self.sources[MODIFY][0]["version"] += 1
        await self.manager.load_remote_plugins(enable_cache=False)
        entered, resume = asyncio.Event(), asyncio.Event()

        async def paused_get(url):
            entered.set()
            await resume.wait()
            return await self.get(url)

        self.catalog.client.get.side_effect = paused_get
        update = asyncio.create_task(self.manager.update_remote_plugin("same"))
        await asyncio.wait_for(entered.wait(), 2)
        self.assertTrue(self.manager.remove_plugin("same"))
        resume.set()
        self.assertFalse(await update)
        self.assertFalse(Path("plugins/same.py").exists())
        self.assertEqual(read_json("data/plugin_dialects.json"), {})
