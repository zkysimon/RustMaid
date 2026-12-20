"""Regression tests for reference-driven API discovery, using stdlib-only fixtures."""

import importlib
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from legacy_api import (
    PACKAGES,
    candidate_plan,
    compare_surface,
    declaration_plan,
    inventory,
)

API = """
class Base:
    def __init__(self, *, flag=False):
        raise AssertionError("constructor ran")

    @property
    def label(self):
        raise AssertionError("getter ran")

    @label.setter
    def label(self, value):
        raise AssertionError("setter ran")

    @classmethod
    def make(cls, value=3):
        raise AssertionError("classmethod ran")

    @staticmethod
    async def handle(value, /):
        raise AssertionError("staticmethod ran")

class Child(Base):
    pass

async def using(value, /, *, options=None):
    raise AssertionError("helper ran")

alias = using

if False:
    def platform_only():
        pass
"""


def write_tree(root, code, moved=False):
    package = root / "pagermaid"
    package.mkdir(parents=True)
    (root / "pyromod").mkdir()
    (root / "pyromod/__init__.py").write_text(
        "__all__ = ['explicit_missing']", encoding="utf-8"
    )
    (package / "__init__.py").write_text(
        "from .api import Base as PublicBase\n__all__ = ['PublicBase'] + ['generated_plugin_name']\n",
        encoding="utf-8",
    )
    (package / "__main__.py").write_text(
        'raise AssertionError("runner imported")', encoding="utf-8"
    )
    (package / "optional.py").write_text(
        'raise ImportError("fixture dependency unavailable")\ndef declared(): pass\n',
        encoding="utf-8",
    )
    if moved:
        (package / "implementation.py").write_text(code, encoding="utf-8")
        (package / "api.py").write_text(
            "from .implementation import *\ndef new_api(): pass\n", encoding="utf-8"
        )
    else:
        (package / "api.py").write_text(code, encoding="utf-8")


def inspect_tree(root, plan):
    with patch.dict(sys.modules), patch.object(sys, "path", [str(root), *sys.path]):
        for name in list(sys.modules):
            if name.split(".")[0] in PACKAGES:
                del sys.modules[name]
        importlib.invalidate_caches()
        return inventory(plan, {})


class LegacySurfaceTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        reference_root = Path(scratch.name) / "old"
        self.candidate_root = Path(scratch.name) / "new"
        write_tree(reference_root, API)
        plan = declaration_plan(reference_root)
        self.assertNotIn("pagermaid.__main__", plan)
        self.reference = inspect_tree(
            reference_root, {"mode": "reference", "modules": plan}
        )
        self.plan = candidate_plan(self.reference)

    def test_reexports_new_apis_and_unavailable_baseline(self):
        write_tree(self.candidate_root, API, moved=True)
        new = inspect_tree(self.candidate_root, self.plan)
        messages = []
        self.assertTrue(compare_surface(self.reference, new, messages.append), messages)
        self.assertEqual(
            self.reference["symbols"]["pagermaid:PublicBase"]["signature"],
            "(*, flag=False)",
        )
        self.assertEqual(
            self.reference["symbols"]["pagermaid.api:Child.make"]["kind"], "classmethod"
        )
        self.assertIn("set", self.reference["symbols"]["pagermaid.api:Base.label"])
        self.assertNotIn("pagermaid.api:new_api", new["symbols"])
        self.assertNotIn("pagermaid:generated_plugin_name", self.reference["symbols"])
        self.assertIn(
            "unavailable", self.reference["symbols"]["pyromod:explicit_missing"]
        )
        self.assertTrue(
            any(
                "BASELINE SYMBOL UNAVAILABLE pagermaid.api:platform_only" in m
                for m in messages
            )
        )
        self.assertTrue(
            any("BASELINE MODULE UNAVAILABLE pagermaid.optional" in m for m in messages)
        )

    def test_exact_old_names_are_reported(self):
        changed = (
            API.replace("*, flag=False", "*, flag=True")
            .replace("@classmethod", "@staticmethod")
            .replace(
                '    @label.setter\n    def label(self, value):\n        raise AssertionError("setter ran")\n',
                "",
            )
            .replace("async def handle(value, /)", "def handle(*, value)")
            .replace("alias = using", "")
        )
        write_tree(self.candidate_root, changed)
        new = inspect_tree(self.candidate_root, self.plan)
        messages = []
        self.assertFalse(compare_surface(self.reference, new, messages.append))
        headings = [line.splitlines()[0] for line in messages]
        for path in ("Base", "Base.label", "Base.make", "Base.handle", "Child.handle"):
            self.assertIn("CHANGED pagermaid.api:" + path, headings)
        self.assertIn("CHANGED pagermaid:PublicBase.make", headings)
        self.assertTrue(
            any("MISSING OR NON-CALLABLE pagermaid.api:alias:" in m for m in messages)
        )


if __name__ == "__main__":
    unittest.main()
