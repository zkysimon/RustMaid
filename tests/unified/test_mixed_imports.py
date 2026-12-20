"""Exercise the canonical plugin loader with two inert facades and one service store."""

import asyncio
import builtins
import importlib
import json
import os
import sys
import unittest
from contextlib import ExitStack
from importlib.machinery import ModuleSpec
from pathlib import Path
from tempfile import TemporaryDirectory
from textwrap import dedent
from types import ModuleType, SimpleNamespace
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]


def stub(name, path=None, **attrs):
    module = ModuleType(name)
    module.__spec__ = ModuleSpec(name, loader=None, is_package=path is not None)
    module.__package__ = module.__spec__.parent
    if path is not None:
        module.__path__ = path
    vars(module).update(attrs)
    sys.modules[name] = module
    parent, _, attr = name.rpartition(".")
    if parent:
        setattr(sys.modules[parent], attr, module)
    return module


class MixedImports(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.plugins = self.root / "plugins"
        self.plugins.mkdir()
        (self.root / "data").mkdir()
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(self.root)
        stack = ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(patch.dict(sys.modules))
        stack.enter_context(patch.object(sys, "meta_path", sys.meta_path.copy()))
        stack.enter_context(patch.object(sys, "path", [str(self.root), *sys.path]))
        for name in list(sys.modules):
            if name.partition(".")[0] in {
                "pagermaid",
                "pagermaid_compat",
                "pyromod",
                "plugins",
                "pyrogram",
                "telethon",
            }:
                del sys.modules[name]

        self.store = {}
        self.scheduler = object()
        self.pyro = stub("pagermaid", [])
        stub("pagermaid.common", [str(ROOT / "pagermaid/common")])
        self.config = SimpleNamespace(PLUGIN_DIALECTS={})
        stub("pagermaid.config", Config=self.config)
        stub("pagermaid_compat", [str(ROOT / "pagermaid_compat")])
        self.migration = Mock(return_value="pyro")
        stub("pagermaid_compat.session", legacy_default=self.migration)
        self.modify = stub("pagermaid_compat.modify", [])
        for root in (self.pyro, self.modify):
            stub(
                root.__name__ + ".services",
                bot=object(),
                sqlite=self.store,
                scheduler=self.scheduler,
            )
            stub(
                root.__name__ + ".listener",
                listener=lambda **options: lambda callback: callback,
            )
        self.pyromod = stub("pyromod", [str(ROOT / "pyromod")])
        self.modify_pyromod = stub("pagermaid_compat.modify_pyromod", [])
        for root in (self.pyromod, self.modify_pyromod):
            stub(root.__name__ + ".feature", NativeType=type("NativeType", (), {}))
        stub("telethon", [], events=object())
        stub("pyrogram", [], Client=object())
        self.loader = importlib.import_module("pagermaid.common._plugin_imports")
        self.app = SimpleNamespace(
            __file__=str(self.root / "modules/__init__.py"),
            module_list=[],
            plugin_list=[],
        )

    def write(self, relative, source):
        path = self.plugins / relative
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_text(dedent(source).lstrip("\n"), encoding="utf-8")
        importlib.invalidate_caches()  # bare preimports also see same-clock-tick fixture files
        return path

    def load(self, *names, reload=False):
        previous = self.app.plugin_list
        self.app.plugin_list = list(names)
        with self.loader.local_imports(
            self.app, previous_plugins=previous, reload=reload
        ):
            return tuple(importlib.import_module("plugins." + name) for name in names)

    async def test_statements_dynamic_imports_and_service_identity(self):
        before = builtins.__import__, importlib.import_module, sys.path.copy()
        body = dedent("""
            import pagermaid.services
            import pagermaid.services as qualified
            from pagermaid import services
            from pagermaid.services import bot
            import pyromod.feature
            from pyromod.feature import NativeType
            import importlib.util
            from importlib import import_module as resolve

            async def command(start):
                await start.wait()
                from pagermaid.services import bot as late
                dynamic = importlib.import_module(".services", package="pagermaid")
                return (pagermaid, qualified, services, bot, late, dynamic,
                        resolve("pagermaid.services"), pyromod,
                        pyromod.feature.NativeType, NativeType)
        """)
        for stem, marker in (
            ("legacy", "from telethon import events"),
            ("modern", "import pyrogram"),
        ):
            self.write(stem + ".py", marker + "\n" + body)
        legacy, modern = self.load("legacy", "modern")
        start = asyncio.Event()
        tasks = [
            asyncio.create_task(module.command(start)) for module in (legacy, modern)
        ]
        await asyncio.sleep(0)
        start.set()
        for module, root, mod, dialect, values in zip(
            (legacy, modern),
            (self.modify, self.pyro),
            (self.modify_pyromod, self.pyromod),
            ("modify", "pyro"),
            await asyncio.gather(*tasks),
        ):
            services = root.services
            self.assertEqual(
                values,
                (
                    root,
                    services,
                    services,
                    services.bot,
                    services.bot,
                    services,
                    services,
                    mod,
                    mod.feature.NativeType,
                    mod.feature.NativeType,
                ),
            )
            self.assertIs(services.sqlite, self.store)
            self.assertIs(services.scheduler, self.scheduler)
            self.assertEqual(module.__pagermaid_dialect__, dialect)
            self.assertFalse(module.__pagermaid_neutral__)
            self.assertEqual(
                module.__file__,
                str(self.plugins / (module.__name__.split(".")[1] + ".py")),
            )
        self.assertEqual(
            (builtins.__import__, importlib.import_module, sys.path), before
        )
        self.assertIs(importlib.import_module("pagermaid.services"), self.pyro.services)
        self.assertIs(importlib.import_module("pyromod.feature"), self.pyromod.feature)

    async def test_shared_package_and_deferred_relative_helpers_in_each_dialect(self):
        self.write(
            "pmkit/__init__.py",
            """
            from pagermaid.services import bot
            from . import api
        """,
        )
        self.write("pmkit/cycle.py", "from . import api")
        self.write(
            "pmkit/api.py",
            """
            from . import cycle
            import cycle as bare_sibling
            from importlib import import_module
            assert cycle is bare_sibling is import_module("cycle")
            from pagermaid.services import bot
            async def lookup(gate):
                await gate.wait()
                from .nested import late
                return bot, late, import_module(".nested.late", __package__)
        """,
        )
        # nested/ is a namespace package. Neither it nor pmkit is an entrypoint.
        late = self.write(
            "pmkit/nested/late.py",
            """
            from ..api import bot as parent_bot
            from pagermaid.services import bot
        """,
        )
        self.write("pmleaf.py", "from pagermaid.services import bot")
        source = dedent("""
            import pmkit.api
            import plugins.pmkit.api as qualified
            from plugins import pmkit as from_root
            from . import pmleaf
            from importlib import import_module
            assert pmkit is from_root is import_module(".pmkit", __package__)
            assert qualified is pmkit.api
            assert pmleaf is import_module("pmleaf")
        """)
        self.write("legacy.py", "import telethon\n" + source)
        self.write("modern.py", "import pyrogram\n" + source)
        legacy, modern = self.load("legacy", "modern")
        self.assertIsNot(legacy.pmkit, modern.pmkit)
        # The second helper namespace may be the first one to load a dataclass.
        # String annotations must resolve against that exact module's globals.
        self.write(
            "pmkit/models.py",
            """
            from __future__ import annotations
            from dataclasses import dataclass
            from typing import ClassVar
            from pagermaid.services import bot

            @dataclass
            class State:
                owner: ClassVar[object] = bot
                value: int
        """,
        )
        for plugin, root in ((modern, self.pyro), (legacy, self.modify)):
            models = plugin.import_module("pmkit.models")
            self.assertEqual(models.__name__, "plugins.pmkit.models")
            self.assertIs(sys.modules[models.State.__module__], models)
            self.assertIs(models.State(4).owner, root.services.bot)
        gate = asyncio.Event()
        pending = asyncio.gather(
            legacy.qualified.lookup(gate), modern.qualified.lookup(gate)
        )
        gate.set()
        for result, module, root in zip(
            await pending, (legacy, modern), (self.modify, self.pyro)
        ):
            bot, helper, dynamic = result
            self.assertIs(helper, dynamic)
            self.assertIs(module.pmkit.api.cycle.api, module.pmkit.api)
            self.assertEqual(
                (
                    module.pmleaf.bot,
                    module.pmkit.bot,
                    bot,
                    helper.parent_bot,
                    helper.bot,
                ),
                (root.services.bot,) * 5,
            )
            self.assertEqual(helper.__pagermaid_dialect__, module.__pagermaid_dialect__)
            self.assertEqual(
                (helper.__name__, helper.__package__, Path(helper.__file__)),
                ("plugins.pmkit.nested.late", "plugins.pmkit.nested", late),
            )

    async def test_suspended_callback_keeps_dialect_when_source_changes_on_reload(self):
        source = dedent("""
            if False:
                import telethon
            from importlib import import_module
            from pagermaid import services

            async def command(entered, proceed):
                entered.set()
                await proceed.wait()
                from pagermaid.services import bot
                from .late_helper import local_bot
                import pyromod.feature
                return services.bot, bot, import_module("pagermaid.services").bot, local_bot(), pyromod
        """)
        path = self.write("switch.py", source)
        self.write(
            "late_helper.py",
            """
            def local_bot():
                from pagermaid.services import bot
                return bot
        """,
        )
        (old,) = self.load("switch")
        entered, proceed = asyncio.Event(), asyncio.Event()
        old_task = asyncio.create_task(old.command(entered, proceed))
        await entered.wait()
        stamp = path.stat().st_mtime_ns
        self.write("switch.py", source.replace("telethon", "pyrogram"))
        os.utime(path, ns=(stamp, stamp))
        (new,) = self.load("switch", reload=True)
        self.assertIsNot(old, new)
        new_task = asyncio.create_task(new.command(entered, proceed))
        proceed.set()
        for result, facade, mod in zip(
            await asyncio.gather(old_task, new_task),
            (self.modify, self.pyro),
            (self.modify_pyromod, self.pyromod),
        ):
            self.assertEqual(result, (facade.services.bot,) * 4 + (mod,))
        (same,) = self.load("switch", reload=True)
        self.assertIs(same, new)

    async def test_package_globals_survive_an_in_flight_dialect_change(self):
        code = """
            import telethon
            from . import child
            async def command(gate):
                await gate.wait()
                from . import deferred
                return child.bot, deferred.bot
        """
        self.write("package/__init__.py", code)
        self.write("package/child.py", "from pagermaid.services import bot")
        self.write("package/deferred.py", "from pagermaid.services import bot")
        (old,) = self.load("package")
        gate = asyncio.Event()
        pending = asyncio.create_task(old.command(gate))
        await asyncio.sleep(0)
        self.write("package/__init__.py", code.replace("telethon", "pyrogram"))
        (current,) = self.load("package", reload=True)
        gate.set()
        self.assertEqual(await pending, (self.modify.services.bot,) * 2)
        self.assertEqual(await current.command(gate), (self.pyro.services.bot,) * 2)

    def test_package_with_an_extended_search_path(self):
        extra = self.root / "resources"
        extra.mkdir()
        (extra / "tool.py").write_text(
            "from pagermaid.services import bot", encoding="utf-8"
        )
        self.write(
            "bundle/__init__.py",
            f"""
            import telethon
            __path__.append({str(extra)!r})
            from . import tool
        """,
        )
        (package,) = self.load("bundle")
        self.assertIs(package.tool.bot, self.modify.services.bot)
        self.assertEqual(package.tool.__name__, "plugins.bundle.tool")
        self.assertEqual(Path(package.tool.__file__), extra / "tool.py")

    def test_flat_helpers_run_once_even_if_discovered_before_the_owner(self):
        trace = []
        stub("pm_trace", trace=trace)
        self.write(
            "a_helper.py",
            """
            import b_state
            from pm_trace import trace
            trace.append(("helper", __pagermaid_dialect__))
        """,
        )
        self.write(
            "b_state.py",
            """
            from pagermaid.services import bot
            from pm_trace import trace
            trace.append(("state", __pagermaid_dialect__))
        """,
        )
        self.write(
            "z_owner.py",
            """
            from telethon import events
            from . import a_helper
        """,
        )
        helper, state, owner = self.load("a_helper", "b_state", "z_owner")
        self.assertIs(owner.a_helper, helper)
        self.assertIs(helper.b_state, state)
        self.assertIs(state.bot, self.modify.services.bot)
        self.assertEqual(trace, [("state", "modify"), ("helper", "modify")])

    def test_classification_and_execution_share_a_source_snapshot(self):
        path = self.write(
            "changing.py", "import telethon\nfrom pagermaid.services import bot"
        )
        klass = self.loader.PluginDialects
        detect = klass.detect

        def replace_after_read(reader, stem, source_path):
            choice = detect(reader, stem, source_path)
            path.write_text(
                "import pyrogram\nfrom pagermaid.services import bot", encoding="utf-8"
            )
            return choice

        with patch.object(klass, "detect", replace_after_read):
            (old,) = self.load("changing")
        self.assertTrue(hasattr(old, "telethon"))
        self.assertIs(old.bot, self.modify.services.bot)
        (current,) = self.load("changing", reload=True)
        self.assertTrue(hasattr(current, "pyrogram"))
        self.assertIs(current.bot, self.pyro.services.bot)

    def test_catalog_migration_overrides_and_hook_markers(self):
        # Hooks consume the dialect marker. The neutral marker describes a Pyro
        # fallback without source or provenance evidence; command prefixes are independent.
        def identify(stem, code):
            self.write(stem + ".py", code)
            (module,) = self.load(stem)
            return module.__pagermaid_dialect__, module.__pagermaid_neutral__

        (self.root / "data/plugin_origins.json").write_text(
            json.dumps({"catalog": "modify", "override": "modify"}), encoding="utf-8"
        )
        (self.root / "data/plugin_dialects.json").write_text(
            json.dumps({"override": "pyro", "yaml_override": "pyro"}), encoding="utf-8"
        )
        self.config.PLUGIN_DIALECTS = {"yaml_override": "modify"}
        self.assertEqual(identify("catalog", "import pyrogram"), ("modify", False))
        self.assertEqual(identify("override", "import telethon"), ("pyro", False))
        self.assertEqual(identify("yaml_override", "pass"), ("modify", False))
        self.assertEqual(
            identify("neutral", "from pagermaid.services import sqlite"), ("pyro", True)
        )
        self.assertEqual(
            identify("ambiguous", "import telethon, pyrogram"), ("pyro", False)
        )
        self.migration.return_value = "modify"
        self.assertEqual(
            identify("migrated", "from pagermaid.services import sqlite"),
            ("modify", False),
        )
        self.assertEqual(identify("native", "import pyrogram"), ("pyro", False))
        both_catalogs = "from pagermaid.listener import listener\n@listener()\nasync def cmd(message): pass"
        self.assertEqual(identify("common_shape", both_catalogs), ("modify", False))

    def test_ast_conventions_package_provenance_and_no_speculative_execution(self):
        api = importlib.import_module("pagermaid_compat.imports")
        detector = api.PluginDialects(self.plugins)
        for stem, source, expected in (
            (
                "legacy",
                "from pagermaid.listener import listener as on\n@on(command='ping')\nasync def fn(context): pass",
                "modify",
            ),
            (
                "modern",
                "from pagermaid.listener import listener\n@listener()\nasync def fn(message): pass",
                "pyro",
            ),
            (
                "two",
                "from pagermaid import listener as l\n@l.listener()\nasync def fn(_, context): pass",
                "pyro",
            ),
            (
                "option",
                "import pagermaid.listener as l\n@l.listener(chats=[7])\nasync def fn(message): pass",
                "modify",
            ),
            (
                "native_on",
                "from pagermaid.services import bot as client\n@client.on(events)\ndef fn(x): pass",
                "modify",
            ),
            (
                "raw",
                "from pagermaid.listener import raw_listener as listen\n@listen(None)\ndef fn(x): pass",
                "pyro",
            ),
            (
                "tele_message",
                "@listener()\nasync def fn(message): return message.chat_id",
                "modify",
            ),
            (
                "late_sdk",
                "from importlib import import_module as load\nclient = load('telethon.client')",
                "modify",
            ),
            (
                "undecorated",
                "from pagermaid import bot\nasync def fn(context): pass",
                "modify",
            ),
            (
                "text",
                "note = 'import telethon'\n# @listener() async def fn(context)",
                None,
            ),
            ("unrelated", "@elsewhere.listener()\nasync def f(context): pass", None),
        ):
            with self.subTest(stem=stem):
                path = self.write(
                    stem + ".py", "raise AssertionError('source executed')\n" + source
                )
                decision = detector.detect(stem, path)
                self.assertEqual(decision.name if decision else None, expected)
        old = self.write("old_plugins/copied.py", "pass")
        self.assertEqual(detector.detect("copied", old).name, "modify")
        checkout = self.write("PagerMaid_Plugins_Pyro-abcdef12345/plugin.py", "pass")
        self.assertEqual(detector.detect("checkout", checkout).name, "pyro")
        self.write(
            "bundle/__init__.py",
            "from pagermaid.services import bot\nfrom .commands import cmd",
        )
        self.write(
            "bundle/commands.py",
            """
            from pagermaid.listener import listener
            @listener(command="ping")
            async def cmd(context):
                from pagermaid.services import bot
                return bot
        """,
        )
        (bundle,) = self.load("bundle")
        self.assertIs(bundle.bot, self.modify.services.bot)
        self.assertEqual(bundle.commands.__pagermaid_dialect__, "modify")
        self.assertEqual(bundle.commands.__package__, "plugins.bundle")

    def test_bare_aliases_preimports_failures_and_emoji_hook(self):
        sys.path.insert(1, str(self.plugins))
        self.write("pm_preloaded.py", "from pagermaid.services import bot")
        direct = importlib.import_module("pm_preloaded")
        self.assertIs(direct.bot, self.pyro.services.bot)
        self.assertFalse(hasattr(direct, "__pagermaid_dialect__"))
        self.write(
            "pm_pre_legacy.py", "import telethon\nfrom pagermaid.services import bot"
        )
        direct_legacy = importlib.import_module("pm_pre_legacy")
        (scoped,) = self.load("pm_pre_legacy")
        self.assertIs(direct_legacy.bot, self.pyro.services.bot)
        self.assertIs(scoped.bot, self.modify.services.bot)
        self.write("pm_qualified.py", "from pagermaid.services import bot")
        qualified = importlib.import_module("plugins.pm_qualified")
        self.write("pm_a.py", "import pm_b\nfrom plugins import pm_b as again")
        self.write("pm_b.py", "import pm_a")
        a, b, preloaded = self.load("pm_a", "pm_b", "pm_preloaded")
        self.assertIs(preloaded, direct)
        self.assertIs(importlib.import_module("pm_qualified"), qualified)
        self.assertIs(a.pm_b, a.again)
        self.assertIs(a.pm_b, sys.modules["pm_b"])
        self.assertIs(b.pm_a, a)

        class NativeStatus:
            def __init__(self, *, document_id, until=None):
                self.document_id, self.until = document_id, until

        stub("pyrogram.raw", [])
        raw = stub("pyrogram.raw.types", EmojiStatus=NativeStatus)
        stub("pyrogram.types", ChatEventLogFilters=object, __all__=[])
        compat = importlib.import_module("pyromod._legacy_types")
        compat.install_legacy_types()
        source = "from pyrogram.raw.types import EmojiStatus, EmojiStatusUntil"
        self.write("pm_emoji.py", source + "\nStatusAlias = EmojiStatus")
        self.write("pm_mod.py", source)
        self.config.PLUGIN_DIALECTS = {"pm_mod": "modify"}
        emoji, modify = self.load("pm_emoji", "pm_mod")
        self.assertIs(emoji.EmojiStatus, compat.EmojiStatus)
        self.assertIs(modify.EmojiStatus, NativeStatus)
        self.assertIs(raw.EmojiStatus, NativeStatus)
        self.write("pm_emoji.py", "from pyrogram.raw.types import EmojiStatus")
        (refreshed,) = self.load("pm_emoji", reload=True)
        self.assertIs(refreshed, emoji)
        self.assertIs(emoji.StatusAlias, NativeStatus)

        self.write("pm_broken.py", "raise RuntimeError('broken dependency')")
        with self.loader.local_imports(self.app):
            for name in ("pm_broken", "plugins.pm_broken"):
                with self.assertRaisesRegex(RuntimeError, "broken dependency"):
                    importlib.import_module(name)
                self.assertNotIn(name, sys.modules)


if __name__ == "__main__":
    unittest.main()
