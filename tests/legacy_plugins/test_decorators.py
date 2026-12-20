"""Checks for cases that the pinned archives cannot exercise, especially indeterminate calls."""

import ast
import sys
import textwrap
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from decorator_audit import assess, collect, compare

CONTRACT = {
    "aliases": {
        "pagermaid.listener.listener": "listener",
        "pagermaid.listener.raw_listener": "raw_listener",
        "pagermaid.example.old_register": "listener",
    },
    "alias_signatures": {},
    "signatures": {
        "listener": [("options", "VAR_KEYWORD", True)],
        "raw_listener": [("filter_s", "POSITIONAL_OR_KEYWORD", True)],
        "sub_command": [("kwargs", "VAR_KEYWORD", True)],
    },
    "literal_option_reads": {"command": [], "description": []},
    "removed_keys": ["command", "description"],
    "known_callables": [
        "pagermaid.listener.listener",
        "pagermaid.listener.raw_listener",
    ],
}


def audit(source, contract=CONTRACT):
    rows = collect(ast.parse(textwrap.dedent(source)), "sample.py")
    return compare(rows, {"sample.py": "catalog"}, contract, contract)


class TestDecoratorShapes(unittest.TestCase):
    def test_aliases_factories_and_registered_receivers(self):
        result = audit("""
            import pagermaid.listener as hooks
            from pagermaid.example import old_register as listen
            alias = listen
            formatter = alias(command=unexecuted())
            @formatter
            def main(): pass
            @main.sub_command(command='help')
            def help_command(): pass
            @hooks.raw_listener(never_evaluate_filter())
            def raw(): pass
            class Local:
                def sub_command(self, key): pass
            local = Local()
            @local.sub_command('sample')
            def unrelated(): pass
        """)
        self.assertEqual(
            result["methods"], {"listener": 1, "sub_command": 1, "raw_listener": 1}
        )
        self.assertEqual(result["counts"]["other"], 1)
        self.assertEqual(result["sites"][0]["form"], "named_factory")
        self.assertEqual(result["counts"]["bound"], 3)

    def test_expansions_shadowing_and_incompatible_calls(self):
        result = audit("""
            from pagermaid.listener import listener as on, raw_listener as raw
            @on(**unknown)
            def uncertain(): pass
            @raw(*args)
            def maybe_raw(): pass
            @on(**{"command": unknown_value()})
            def literal_keys(): pass
            @on(**{42: 'not a keyword'})
            def invalid_key(): pass
            @on(command='a', **{"command": 'b'})
            def duplicate(): pass
            @on
            def missing_factory_call(): pass
            @raw()
            def missing_filter(): pass
            if flag:
                on = choose()
            @on()
            def ambiguous(): pass
            def wrapped(raw):
                @raw()
                def shadowed(): pass
        """)
        self.assertEqual(result["counts"]["dynamic"], 2)
        self.assertEqual(result["expansions"], {"dynamic_args": 1, "dynamic_kwargs": 1})
        self.assertEqual(result["counts"]["bound"], 1)
        self.assertEqual(result["counts"]["rejected"], 4)
        self.assertEqual(result["counts"]["unresolved"], 2)

    def test_conditional_import_and_native_keyword(self):
        base = {
            **CONTRACT,
            "native_builder_parameters": {
                "NewMessage": [("chats", "KEYWORD_ONLY", False)],
                "MessageEdited": [("chats", "KEYWORD_ONLY", False)],
            },
        }
        result = audit(
            """
            try:
                from pagermaid.listener import listener as on
            except ImportError:
                from pagermaid.listener import listener as on
            @on(chats=an_expression, command='help')
            def good(): pass
            @on(unrecognized=True)
            def study(): pass
        """,
            base,
        )
        self.assertEqual(result["counts"]["bound"], 1)
        self.assertEqual(result["counts"]["builder_review"], 1)
        item = result["sites"][0]
        narrower = {**base, "signatures": {**base["signatures"], "listener": []}}
        self.assertEqual(assess(item, narrower)["status"], "rejected")
        self.assertEqual(
            compare([item], {"sample.py": "catalog"}, base, narrower)["regressions"],
            [["sample.py", 6]],
        )


if __name__ == "__main__":
    unittest.main()
