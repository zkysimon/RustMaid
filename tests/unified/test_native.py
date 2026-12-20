"""Offline conformance tests for the compiled event candidate registry."""

import gc
import itertools
import random
import re
import unittest

from _pagermaid_native import Router, split_arguments

SIMPLE = re.compile(r"[a-zA-Z0-9_-]+(?: [a-zA-Z0-9_-]+)*")
QUALIFIER = {
    "pyro": "pyro",
    "pyrogram": "pyro",
    "modify": "modify",
    "telethon": "modify",
}


def reference_pattern(sdk, command, prefixes):
    """Apply the SDK pattern to literal records; regex aliases always survive."""
    if not SIMPLE.fullmatch(command):
        return None
    if not prefixes:
        return re.compile(r"(?!)")
    alternatives = []
    for prefix in set(prefixes):
        if prefix == "/":
            qualifier = QUALIFIER.get(sdk, "(?:pyro|modify)")
            alternatives.append(rf"/(?:{qualifier}:)?")
        else:
            alternatives.append(re.escape(prefix))
    return re.compile(
        rf"^({'|'.join(alternatives)}){command}(?: |$)([\s\S]*)", re.IGNORECASE
    )


def reference_registry(records):
    rows = [
        (slot, kind, reference_pattern(sdk, command, prefixes))
        for slot, _, sdk, kind, command, prefixes in sorted(
            records, key=lambda row: row[1]
        )
    ]

    def match(kind, text):
        return tuple(
            slot
            for slot, event, pattern in rows
            if event in ("*", kind) and (pattern is None or pattern.match(text))
        )

    return match


class RouterTests(unittest.TestCase):
    def test_priority_then_registration_order_across_kinds_and_sdks(self):
        large = 1 << 130
        records = [
            (8, 0, "pyro", "new", "plugin", "/"),
            (6, 0, "modify", "*", "plugin add", "/"),
            (large, -large, "pyro", "new", "", ""),
            (4, 0, "modify", "new", "plugin add", "/"),
            (8, 0, "pyro", "new", "plugin add", "/"),
            (-large, 0, "modify", "*", "", ""),
            (2, large, "pyro", "edit", "", ""),
        ]
        router = Router(records=iter(records))
        self.assertEqual(
            router.match(kind="new", text="/plugin add x"), (large, 8, 6, 4, 8, -large)
        )
        self.assertEqual(router.match("edit", "/plugin add"), (6, -large, 2))
        self.assertEqual(router.match("other", "/plugin add"), (6, -large))
        self.assertEqual(router.match("*", "/plugin add"), (6, -large))
        self.assertEqual(router.match("new", ""), (large, -large))
        self.assertEqual(Router([]).match("new", "/cmd"), ())

    def test_literal_boundaries_and_nested_subcommands(self):
        router = Router(
            [
                (0, 0, "pyro", "new", "cmd", ",，-/"),
                (1, 0, "pyro", "new", "cmd show", ",，-/"),
                (2, 0, "pyro", "new", "cmd show all", ",，-/"),
                (3, 0, "pyro", "new", "cmd-2_X", ",，-/"),
            ]
        )
        cases = {
            "/CMD": (0,),
            "，cmd\n": (0,),
            ",cmd\r\n": (),
            "-cmd\n\n": (),
            ",cmd\t": (),
            ",cmd\u00a0": (),
            ",cmd\nx": (),
            ",cmd \nanything": (0,),
            "/cmd\r": (),
            "/cmd!": (),
            "/cmd show\n": (0, 1),
            "/cmd show\n\n": (0,),
            "/cmd  show all": (0,),
            "/cmd show all": (0, 1, 2),
            "/cmd show all  extra\r\n": (0, 1, 2),
            "/cmd show allx": (0, 1),
            "-CMD-2_x": (3,),
            "/cmd-2_x\0": (),
            "!cmd": (),
            "": (),
        }
        for text, expected in cases.items():
            with self.subTest(text=text):
                self.assertEqual(router.match("new", text), expected)

    def test_unfiltered_aliases_on_unrelated_text(self):
        aliases = [
            "",
            "a|b",
            ".*",
            r"hi\d+",
            "x.y",
            "(?i:okay)",
            "a+",
            "中文",
            "go  next",
            " end",
            "start ",
            "a\tb",
            "a\0b",
            "status?",
        ]
        records = [(n, 1, "modify", "*", cmd, "") for n, cmd in enumerate(aliases)]
        records.append((100, 0, "pyro", "new", "plain", ""))
        router = Router(records)
        for kind, text in itertools.product(
            ("edit", "callback", "*"), ("", "b", "/go  next", "plain")
        ):
            self.assertEqual(router.match(kind, text), tuple(range(len(aliases))))
        self.assertEqual(router.match("new", "/plain"), tuple(range(len(aliases))))

    def test_qualified_slash_commands(self):
        router = Router(
            [
                (1, 0, "pyro", "new", "plugin", "/,"),
                (2, 0, "modify", "new", "plugin", "/-"),
                (3, 0, "modify", "*", "plugin list", "/"),
                (4, 0, "pyro", "new", "plugin list", ","),
                (5, 0, "pyro", "edit", "plugin", "/"),
                (6, 0, "modify", "new", "", ""),
            ]
        )
        for text, expected in [
            ("/plugin list", (1, 2, 3, 6)),
            ("/PYRO:pLUGIN list", (1, 6)),
            ("/modİfy:PLUGIN Liſt\n", (2, 3, 6)),
            ("/MODıFY:plugin list arg", (2, 3, 6)),
            (",pyro:plugin", (6,)),
            ("-modify:plugin", (6,)),
            ("/another:plugin", (6,)),
            ("/modify:", (6,)),
            ("/modify:plugin\nx", (6,)),
            (",plugin list", (1, 4, 6)),
        ]:
            with self.subTest(text=text):
                self.assertEqual(router.match("new", text), expected)
        self.assertEqual(router.match("edit", "/pyro:plugin"), (5,))
        self.assertEqual(router.match("edit", "/modify:plugin list"), (3,))

    def test_unicode_case_equivalences_and_arbitrary_prefix_sets(self):
        records = [
            (0, 0, "pyro", "new", "skis", "/"),
            (1, 0, "pyro", "new", "ss", "/"),
            (2, 0, "modify", "new", "test", "Σ\u0345µ"),
            (3, 0, "modify", "new", "test", "Kſı"),
            (4, 0, "modify", "new", "test", "😀\0\ud800]\u212a"),
            (5, 0, "modify", "new", "test", "-]^[\\|*，"),
            (6, 0, "pyro", "new", "test", "/，,///，，,"),
        ]
        match = Router(records).match
        reference = reference_registry(records)
        for letters in itertools.product("sSſ", "kKK", "iIİı", "sSſ"):
            text = "/" + "".join(letters)
            self.assertEqual(match("new", text), (0,), ascii(text))
        self.assertEqual(match("new", "/ß"), ())
        for prefix in "Σσς\u0345ΙιιµμΜKkKsSſiIİı😀\0\ud800]^-\\|*，/,Åβ":
            text = prefix + "tEſt"
            self.assertEqual(match("new", text), reference("new", text), ascii(text))
        weird_kind = "raw\0\udfff😀"
        weird = Router([(17, 1, "pyro", weird_kind, "", "")])
        self.assertEqual(weird.match(weird_kind, "\ud800"), (17,))
        self.assertEqual(weird.match("raw", "\ud800"), ())

    def test_ascii_literal_equivalents_in_running_unicode_database(self):
        rows = [
            (cp, 0, "pyro", "new", chr(cp), "/") for cp in range(ord("a"), ord("z") + 1)
        ]
        native = Router(rows).match
        reference = reference_registry(rows)
        ascii_letter = re.compile("[a-z]", re.IGNORECASE)
        # Ask this interpreter's regex engine for every non-ASCII character
        # that can match an indexed ASCII letter, across all Unicode planes.
        for start in range(128, 0x110000, 4096):
            block = "".join(map(chr, range(start, min(start + 4096, 0x110000))))
            for found in ascii_letter.finditer(block):
                text = "/" + found[0]
                self.assertEqual(
                    native("new", text), reference("new", text), ascii(text)
                )

    def test_seeded_differential_against_regex(self):
        rng = random.Random(0xC0FFEE)
        kinds = ("new", "edit", "callback_query", "raw", "*")
        sdks = ("pyro", "modify", "pyrogram", "telethon", "custom")
        prefixes = (",，/", "-/", "!", "", "Σk", "😀|", "ſ_/", "\0", "\ud800")
        commands = [
            "ping",
            "ski",
            "plugin",
            "plugin install",
            "plugin install all",
            "plugin list",
            "CMD_42",
            "cmd-42",
            "ss",
            "",
            "a(?:b)?",
            "a|^else",
            "中文",
            "a  b",
            r"x\s+y",
        ]
        commands.extend(f"task{i:03}" for i in range(280))
        rows = [
            (
                i % 313,
                rng.randint(-4, 4),
                rng.choice(sdks),
                rng.choice(kinds),
                command,
                rng.choice(prefixes),
            )
            for i, command in enumerate(commands + commands[:15] * 8)
        ]
        native = Router(rows).match
        reference = reference_registry(rows)
        endings = (
            "",
            " ",
            "  args",
            "\n",
            "\n\n",
            "\t",
            "\r\n",
            "\u00a0",
            "\0",
            "x",
            "  x\n y",
        )
        for _ in range(1800):
            _, _, sdk, event, command, prefix_set = rng.choice(rows)
            prefix = rng.choice(prefix_set or "?!")
            if rng.randrange(3) == 0:
                prefix = rng.choice("/，,-😀\0σςµKſı\udfff")
            qualifier = ""
            if prefix == "/" and rng.randrange(2):
                qualifier = (
                    rng.choice((QUALIFIER.get(sdk, "pyro"), "modİfy", "PYRO", "other"))
                    + ":"
                )
            command = rng.choice(
                (
                    command,
                    command.upper(),
                    command.translate(str.maketrans("kis", "Kıſ")),
                )
            )
            text = prefix + qualifier + command + rng.choice(endings)
            event = rng.choice(kinds + ("absent",)) if rng.randrange(3) == 0 else event
            self.assertEqual(
                native(event, text), reference(event, text), ascii((event, text))
            )

    def test_immutable_replacement_and_failed_construction(self):
        first = [(0, 3, "pyro", "new", "old", "/")]
        old = Router(first)
        first[:] = [(7, 1, "modify", "new", "next", "-")]
        new = Router(first)
        first.clear()
        self.assertEqual(old.match("new", "/old"), (0,))
        self.assertEqual(new.match("new", "/old"), ())
        self.assertEqual(new.match("new", "-next"), (7,))
        with self.assertRaises((AttributeError, TypeError)):
            old.records = []
        with self.assertRaises(TypeError):
            Router.match = lambda *_: ()
        with self.assertRaises(TypeError):
            type("MutableRouter", (Router,), {})
        # Reinitializing an existing object cannot replace its immutable index.
        try:
            old.__init__([])
        except TypeError:
            pass
        self.assertEqual(old.match("new", "/old"), (0,))

        class BrokenIterable(Exception):
            pass

        def broken():
            yield (3, 2, "pyro", "new", "ski", "Σ")
            raise BrokenIterable("registration failed")

        with self.assertRaisesRegex(BrokenIterable, "registration failed"):
            Router(broken())
        gc.collect()
        self.assertEqual(old.match("new", "/old"), (0,))

    def test_type_errors_at_api_boundary(self):
        good = (0, 0, "pyro", "new", "cmd", "/")
        for bad in (None, 42, [good[:-1]], [[*good]], [good + (None,)]):
            with self.subTest(bad=bad), self.assertRaises(TypeError):
                Router(bad)
        for index, invalid in enumerate(("0", 1.5, b"pyro", None, b"cmd", ["/"])):
            record = list(good)
            record[index] = invalid
            with self.subTest(index=index), self.assertRaises(TypeError):
                Router([tuple(record)])
        router = Router([good])
        for arguments in [(None, ""), ("new", b"/cmd"), ("new",), ()]:
            with self.assertRaises(TypeError):
                router.match(*arguments)
        for arguments in [(None,), (b"",), ("x", 3), ()]:
            with self.assertRaises(TypeError):
                split_arguments(*arguments)


class SplitArgumentsTests(unittest.TestCase):
    def test_exact_listener_parameters_and_argument_string(self):
        arguments = (
            "",
            " ",
            "  ",
            "x",
            " x ",
            "x  y",
            "\t",
            "\tx\ny\n",
            "\u00a0x\u3000",
            "\0😀\ud800 ",
        )
        commands = (None, "list", "", " x ", "\t", "子命令")
        for raw, subcommand in itertools.product(arguments, commands):
            with self.subTest(raw=raw, subcommand=subcommand):
                parameters = raw.split(" ")
                if parameters == [""]:
                    parameters = []
                expected_raw = raw
                if subcommand is not None:
                    parameters.insert(0, subcommand)
                    expected_raw = f"{subcommand} {raw}".strip()
                result = split_arguments(arguments=raw, subcommand=subcommand)
                self.assertIsInstance(result, tuple)
                self.assertIsInstance(result[0], list)
                self.assertEqual(result, (parameters, expected_raw))
        self.assertEqual(split_arguments("  a b "), (["", "", "a", "b", ""], "  a b "))
        parameters, _ = split_arguments("")
        parameters.append("changed")
        self.assertEqual(split_arguments(""), ([], ""))


if __name__ == "__main__":
    unittest.main()
