"""Live prefix settings, database publication and both production SDK listeners."""

import asyncio
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import unittest
from contextlib import closing
from pathlib import Path
from unittest.mock import patch

from sqlitedict import SqliteDict

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
KEY = "pagermaid.command_prefixes"


class SettingsTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        from pagermaid_compat import prefixes

        self.prefixes = prefixes
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "data.sqlite"
        self.store = SqliteDict(str(self.path), autocommit=True)
        self.addCleanup(self.store.close)
        isolated = patch.multiple(
            prefixes, _store=self.store, _live=None, _needs_repair=False
        )
        isolated.start()
        self.addCleanup(isolated.stop)

    async def test_defaults_deduplication_and_reopen(self):
        p = self.prefixes
        self.assertEqual(p.current(), ("-", ",", "，"))
        self.assertEqual((p.preferred(), p.preferred("modify")), (",", "-"))
        self.assertNotIn(KEY, self.store)
        original = ["!!", "!", "!!", "👩‍💻"]
        values = await p.update("set", original)
        original.clear()
        self.assertEqual(values, ("!!", "!", "👩‍💻"))
        self.assertEqual(await p.update("add", ["!", "🙂", "🙂"]), (*values, "🙂"))
        self.assertEqual(await p.update("remove", ["!", "🙂"]), ("!!", "👩‍💻"))
        with SqliteDict(str(self.path), autocommit=True) as reopened:
            p.initialize(reopened)
            self.assertEqual(p.current(), ("!!", "👩‍💻"))
            self.assertEqual(p.preferred("modify"), "!!")
            self.assertEqual(await p.update("reset", []), p.DEFAULTS)
        self.assertEqual(self.store[KEY], p.DEFAULTS)

    async def test_invalid_updates_do_not_change_storage_or_memory(self):
        p = self.prefixes
        await p.update("set", "!/")
        for action, values in (
            ("set", []),
            ("add", [""]),
            ("set", ["a b"]),
            ("set", ["\t"]),
            ("set", ["/"]),
            ("set", ["/pyro:"]),
            ("set", ["/!"]),
            ("set", ["\0"]),
            ("set", ["\udfff"]),
            ("set", ["\u200b"]),
            ("set", ["\u200d"]),
            ("set", ["\ufe0f"]),
            ("set", ["👩\u200d"]),
            ("set", ["\u2800"]),
            ("set", ["\u3164"]),
            ("set", [5]),
            ("set", None),
            ("remove", ["!/"]),
            ("remove", ["?"]),
            ("reset", ["?"]),
            ("unknown", ["?"]),
        ):
            with (
                self.subTest(action=action, values=values),
                self.assertRaises(ValueError),
            ):
                await p.update(action, values)
            self.assertEqual(p.current(), ("!/",))
            self.assertEqual(self.store[KEY], ("!/",))

    async def test_malformed_saved_value_is_repaired_only_by_explicit_update(self):
        p = self.prefixes
        self.store[KEY] = ["/", "bad value"]
        with self.assertLogs("pagermaid_compat.prefixes", level="WARNING") as logs:
            self.assertEqual(p.current(), p.DEFAULTS)
            self.assertIsNotNone(p.OwnerPattern("prefix", "app").match(",prefix reset"))
            self.assertEqual(p.current(), p.DEFAULTS)
        self.assertEqual(len(logs.output), 1)
        self.assertIn(KEY, logs.output[0])
        self.assertEqual(self.store[KEY], ["/", "bad value"])
        self.assertEqual(await p.update("reset"), p.DEFAULTS)
        self.assertEqual(self.store[KEY], p.DEFAULTS)

    async def test_longest_literal_prefix_keeps_original_regex_groups(self):
        p = self.prefixes
        await p.update("set", ["a", "abc", "¡.*[\\", "👩‍💻", "Aß", "!"])
        for scope in ("pyro", "modify"):
            pattern = p.OwnerPattern("ski now", scope)
            cached = pattern.compiled()
            for prefix in p.current():
                for qualifier in ("", f"{scope}:"):
                    text = f"{prefix}{qualifier}ſKİ NoW  \n!x"
                    match = pattern.match(text)
                    self.assertIs(match.string, text)
                    self.assertEqual(match.groups(), (prefix, " \n!x"))
                    self.assertEqual(match.span(1), (0, len(prefix)))
                    self.assertIn(p.routing_text(text)[0], ",，-")
                    self.assertIs(pattern.compiled(), cached)
            self.assertIsNone(pattern.match("¡xxxxxſKİ now"))
            self.assertIsNone(pattern.match("aẞski now"))
            self.assertIsNone(pattern.match("/ski now"))
            self.assertIsNotNone(pattern.match("👩‍💻ski now\n"))
        # With naive regex alternation the engine can backtrack from "abc" to
        # "a" and run "bcgo" even though candidate routing consumed "abc".
        self.assertIsNone(p.OwnerPattern("bcgo", "pyro").match("abcgo"))
        self.assertEqual(p.routing_text("abcgo"), ",go")
        self.assertEqual(p.routing_text("!modİfy:ski now"), "-ski now")
        self.assertEqual(p.routing_text("!PYRO:ski now"), ",ski now")
        self.assertEqual(p.routing_text("/modify:ski now"), "/modify:ski now")
        self.assertEqual(p.routing_text(",ski now"), "")
        self.assertEqual(p.routing_text("ordinary text"), "ordinary text")

    async def test_inflight_routing_and_regex_share_one_snapshot(self):
        from _pagermaid_native import Router

        p = self.prefixes
        native = Router([(0, 0, "pyro", "new", "cmd", ",，-")])
        pattern = p.OwnerPattern("cmd", "pyro")
        with p.packet_scope():
            first = pattern.compiled()
            self.assertEqual(native.match("new", p.routing_text(",cmd")), (0,))
            await p.update("set", ["!!"])
            self.assertEqual((p.current(), p.preferred()), (("!!",), "!!"))
            self.assertIs(pattern.compiled(), first)
            self.assertIsNotNone(pattern.match(",cmd"))
            self.assertEqual(p.ownership_key(",cmd"), ",")
            self.assertEqual(native.match("new", p.routing_text("!!cmd")), ())
            with p.packet_scope():
                self.assertEqual(native.match("new", p.routing_text("!!cmd")), (0,))
                self.assertEqual(pattern.match("!!cmd").groups(), ("!!", ""))
                self.assertIsNone(pattern.match(",cmd"))
                self.assertIsNone(p.ownership_key(",cmd"))
            self.assertIsNotNone(pattern.match(",cmd"))
        self.assertIsNone(pattern.match(",cmd"))

    async def test_concurrent_changes_and_database_write_failure(self):
        p = self.prefixes
        extras = tuple(f"!{i}" for i in range(24))
        await asyncio.gather(*(p.update("add", [item, item]) for item in extras))
        self.assertCountEqual(p.current(), (*p.DEFAULTS, *extras))
        committed = p.current()
        self.assertEqual(self.store[KEY], committed)
        # The trigger succeeds inside the REPLACE. Its deferred foreign key
        # fails at SQLite's commit boundary and rolls back the prefix change.
        with closing(sqlite3.connect(self.path)) as db, db:
            db.execute("CREATE TABLE prefix_parent (id INTEGER PRIMARY KEY)")
            db.execute(
                "CREATE TABLE prefix_child (parent INTEGER REFERENCES prefix_parent(id) "
                "DEFERRABLE INITIALLY DEFERRED)"
            )
            db.execute(
                'CREATE TRIGGER reject_prefix_write AFTER INSERT ON "unnamed" '
                "BEGIN INSERT INTO prefix_child VALUES (1); END"
            )
        self.store.conn.execute("PRAGMA foreign_keys=ON")
        self.store.commit()
        with self.assertLogs(level="ERROR"), self.assertRaises(sqlite3.IntegrityError):
            await p.update("set", ["?"])
        self.assertIs(p.current(), committed)
        self.assertEqual(self.store[KEY], committed)

    async def test_readers_keep_last_commit_and_cancelled_writer_finishes(self):
        p = self.prefixes
        entered, release = threading.Event(), threading.Event()
        original = SqliteDict.__setitem__

        def slow_write(store, key, value):
            if value == ("!",):
                entered.set()
                if not release.wait(10):
                    raise TimeoutError("test never released the pending write")
            return original(store, key, value)

        with patch.object(SqliteDict, "__setitem__", slow_write):
            task = asyncio.create_task(p.update("set", ["!"]))
            try:
                self.assertTrue(await asyncio.to_thread(entered.wait, 5))
                self.assertEqual(p.current(), p.DEFAULTS)
                self.assertNotIn(KEY, self.store)
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await task
            finally:
                release.set()
            self.assertEqual(await p.update("add", ["?"]), ("!", "?"))
            self.assertEqual(self.store[KEY], p.current())


class ListenerTests(unittest.TestCase):
    def test_already_registered_sdk_listeners_in_one_offline_instance(self):
        with patch.object(sys, "path", [str(ROOT / "tests/compat"), *sys.path]):
            from compare import child_environment
        with tempfile.TemporaryDirectory(prefix="pagermaid-prefixes-") as temp:
            directory = Path(temp).resolve()
            (directory / "data").mkdir()
            shutil.copyfile(ROOT / "config.gen.yml", directory / "data/config.yml")
            with SqliteDict(str(directory / "data/data.sqlite"), autocommit=True) as db:
                db[KEY] = ["/reserved"]
            shutil.copytree(
                ROOT / "languages/built-in", directory / "languages/built-in"
            )
            (directory / "plugins").mkdir()
            (directory / "plugins/__init__.py").touch()
            for name in ("remember.py", "recall.py"):
                shutil.copyfile(HERE / "fixtures" / name, directory / "plugins" / name)
            result = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    "-X",
                    "utf8",
                    str(Path(__file__).resolve()),
                    "--instance",
                ],
                cwd=directory,
                env=child_environment(directory),
                capture_output=True,
                encoding="utf-8",
                errors="replace",
                timeout=120,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    async def instance(self):
        sys.path.insert(0, str(HERE))
        from offline import PEER, product

        async with product(ROOT) as (stream, _, services):
            from pagermaid._dispatch import Registration
            from pagermaid.static import help_messages
            from pagermaid_compat import prefixes

            async def output(text, *expected, **options):
                replies = await stream.send(text, **options)
                self.assertEqual([r.message for r in replies], list(expected), text)

            pyro_help = help_messages["pyro:stamp"]
            modify_help = help_messages["modify:stamp"]
            self.assertEqual(prefixes.current(), prefixes.DEFAULTS)
            self.assertEqual(services.sqlite[KEY], ["/reserved"])
            self.assertEqual(len(await stream.send(",prefix reset")), 1)
            self.assertEqual(services.sqlite[KEY], prefixes.DEFAULTS)
            emoji = "👩‍💻"
            replies = await stream.send(f",prefix set {emoji}")
            self.assertEqual(len(replies), 1)
            self.assertEqual(prefixes.current(), (emoji,))
            self.assertEqual(services.sqlite[KEY], (emoji,))
            self.assertIn(f"{emoji}pyro:stamp", pyro_help["use"])
            self.assertIn(f"{emoji}modify:stamp", modify_help["use"])
            # Each SDK can reuse an event for subsequent handlers which update
            # its matches. Capture the actual SDK match during this invocation.
            matches = {}
            original = Registration.set_arguments

            def capture(registration, event, get_match, *args):
                matches[registration.command] = get_match()
                return original(registration, event, get_match, *args)

            with patch.object(Registration, "set_arguments", capture):
                await output(f"{emoji}remember  one", "Remembered  one")
                await output(f"{emoji}recall check", "Recall check  one")
            pyro = sys.modules["plugins.remember"].commands[-1][1]
            modify = sys.modules["plugins.recall"].commands[-1][1]
            self.assertEqual(matches["remember"].groups(), (emoji, " one"))
            self.assertEqual(str(pyro.text), f"{emoji}remember  one")
            self.assertEqual(matches["recall"].groups(), (emoji, "check"))
            self.assertEqual(modify.raw_text, f"{emoji}recall check")
            await output(f"{emoji}stamp ambiguous")
            await output(f"{emoji}PYRO:stamp first", "Pyro stamp first")
            await output(
                f"{emoji}modİfy:stamp second", "Modify stamp second", edited=True
            )
            await output(f"{emoji}modify:stamp stranger", sender=PEER)
            await output("/modify:stamp stranger", sender=PEER)
            await output(",remember removed command")
            await output(",literal raw", "Pyro literal raw")
            await output("-literal raw", "Modify literal raw")
            self.assertEqual(len(await stream.send(f"{emoji}prefix reset")), 1)
            self.assertIn(",stamp", pyro_help["use"])
            self.assertIn("-stamp", modify_help["use"])
            await output("，stamp restored", "Pyro stamp restored")
            await output("-stamp restored", "Modify stamp restored")


if __name__ == "__main__":
    if sys.argv[1:] == ["--instance"]:
        asyncio.run(ListenerTests().instance())
    else:
        unittest.main()
