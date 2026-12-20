"""Contracts shared by both SDK registrations in the compiled application core."""

import tempfile
import unittest
from pathlib import Path

import _pagermaid_native as core


class RuntimeCoreTests(unittest.TestCase):
    def test_mixed_command_ownership_and_qualified_sudo(self):
        registry = core.new_namespaces()
        core.claim(registry, "notes", "modify")
        self.assertTrue(core.accepts_sudo(registry, "notes", "modify", "/notes"))
        self.assertTrue(core.accepts_sudo(registry, "notes", "modify", ",notes"))
        core.claim(registry, "notes", "pyro")
        for scope in ("pyro", "modify"):
            self.assertFalse(core.accepts_sudo(registry, "notes", scope, "/notes"))
            self.assertTrue(
                core.accepts_sudo(registry, "notes", scope, f"/{scope}:notes")
            )
        for text in ("/modİfy:notes", "/modıfy:notes"):
            self.assertTrue(core.accepts_sudo(registry, "notes", "modify", text))
            self.assertFalse(core.accepts_sudo(registry, "notes", "pyro", text))
        self.assertFalse(core.accepts_sudo(registry, "notes", "modify", "/pyro:notes"))
        self.assertTrue(core.accepts_sudo(registry, "notes", "modify", "-notes"))
        self.assertFalse(core.accepts_sudo(registry, "notes", "pyro", "-notes"))
        self.assertFalse(core.accepts_sudo(registry, "notes", "modify", "，notes"))
        self.assertTrue(core.accepts_sudo(registry, "notes", "pyro", ",notes"))
        with self.assertRaises(ValueError):
            core.claim(registry, "notes", "invalid")

    def test_service_values_are_bound_at_invocation(self):
        view, first, second = object(), object(), object()
        provider = {"Client": first}
        plan = (
            ("event", "Message", "Event"),
            ("context", "_empty", None),
            ("bot", "Client", "Bot"),
            ("command", "_empty", "Command"),
            ("unknown", "_empty", "Unknown"),
        )
        for expected in (first, second):
            provider["Client"] = expected
            self.assertEqual(
                core.bind_arguments(plan, view, provider.get, {"command": "test"}),
                {
                    "event": view,
                    "context": view,
                    "bot": expected,
                    "command": "test",
                    "unknown": None,
                },
            )

    def test_an_empty_storage_is_still_a_service(self):
        storage = {}
        params = (("db", "SqliteDict", "Db"),)
        values = core.bind_arguments(params, None, {"SqliteDict": storage}.get, {})
        self.assertIs(values["db"], storage)

    def test_kernel_discovers_both_plugin_types_and_disabled_files(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            for filename in (
                "legacy-modify.py",
                "新插件.py",
                ".private.py",
                "off.py.disabled",
                "__init__.py",
                "deps.txt",
            ):
                (directory / filename).touch()
            (directory / "stuff.py").mkdir()
            active, disabled = core.scan_plugins(directory)
            self.assertEqual(set(active), {"legacy-modify", "新插件"})
            self.assertEqual(disabled, ["off"])


if __name__ == "__main__":
    unittest.main()
