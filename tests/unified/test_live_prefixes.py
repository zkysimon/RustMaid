"""Verify live owner prefixes through chat on one application and its subsequent reboot."""

import asyncio
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

if __package__:
    from .offline import OWNER, PEER, STRANGER, product
    from .test_topic_plugins import FORUM, ForumTelegram, enqueue
else:
    sys.path.insert(0, str(HERE))
    from offline import OWNER, PEER, STRANGER, product
    from test_topic_plugins import FORUM, ForumTelegram, enqueue


DEFAULTS = ("-", ",", "，")
UNICODE_PREFIX = "※※"
BOOKS = {"cards": ("prefix_pyro", "Pyro"), "notes": ("prefix_modify", "Modify")}


class PrefixTelegram(ForumTelegram):
    """Use the existing forum RPC recorder for regular and channel messages."""

    def __init__(self):
        super().__init__()
        self.resume_edits.set()

    async def invoke(self, query, **options):
        return await self.send(query, **options)


class LivePrefixes(unittest.TestCase):
    def test_change_prefixes_and_reboot_same_instance(self):
        with patch.object(sys, "path", [str(ROOT / "tests/compat"), *sys.path]):
            from compare import child_environment

        with tempfile.TemporaryDirectory(prefix="pagermaid-live-prefix-") as name:
            stage = Path(name).resolve()
            (stage / "data").mkdir()
            shutil.copyfile(ROOT / "config.gen.yml", stage / "data/config.yml")
            shutil.copytree(ROOT / "languages/built-in", stage / "languages/built-in")
            # Existing aliases must keep using the underlying command's permission.
            (stage / "data/alias.json").write_text(
                json.dumps({"pybook": "cards", "tlbook": "notes"}), encoding="utf-8"
            )
            plugins = stage / "plugins"
            plugins.mkdir()
            (plugins / "__init__.py").touch()
            for leaf in ("remember", "recall", "prefix_pyro", "prefix_modify"):
                shutil.copyfile(
                    HERE / "fixtures" / f"{leaf}.py", plugins / f"{leaf}.py"
                )

            env = child_environment(stage)
            for boot in ("configure", "restart"):
                # The first process fully shuts down before the new interpreter
                # opens the same account session, plugins, config and SQLite files.
                result = subprocess.run(
                    [
                        sys.executable,
                        "-I",
                        "-B",
                        "-X",
                        "utf8",
                        str(Path(__file__).resolve()),
                        "--instance",
                        boot,
                    ],
                    cwd=stage,
                    env=env,
                    capture_output=True,
                    encoding="utf-8",
                    errors="replace",
                    check=False,
                    timeout=150,
                )
                self.assertEqual(
                    result.returncode, 0, f"{boot} boot\n{result.stdout}{result.stderr}"
                )
                print(f"{boot} boot. {result.stdout.strip()}", flush=True)

    async def instance(self, boot):
        async with product(ROOT, telegram_factory=PrefixTelegram) as (
            stream,
            view,
            services,
        ):
            from pagermaid import modules

            self.stream = stream
            self.services = services
            self.last_management_reply = None
            self.assertEqual(
                set(modules.plugin_list),
                {"remember", "recall", "prefix_pyro", "prefix_modify"},
            )
            self.assertIs(sys.modules["plugins.remember"].bot, stream.primary)
            self.assertIs(sys.modules["plugins.recall"].bot, view)
            if boot == "configure":
                await self.configure()
            else:
                await self.restart()

    async def reply(self, text, *expected, sender=OWNER):
        requests = await self.stream.send(text, sender=sender)
        self.assertEqual(
            [request.message for request in requests],
            list(expected),
            f"{text!r}. Last prefix command reply: {self.last_management_reply!r}",
        )
        return requests

    async def manage(self, text, *, invalid=False):
        from pagermaid.utils import lang

        requests = await self.stream.send(text)
        self.assertEqual(len(requests), 1, f"Expected one management reply to {text!r}")
        self.last_management_reply = requests[0].message
        self.assertTrue(self.last_management_reply.strip(), text)
        self.assertEqual(
            lang("prefix_invalid") in self.last_management_reply,
            invalid,
            self.last_management_reply,
        )

    async def page(
        self, prefix, alias, payload, *, sender=OWNER, forum=False, child="page"
    ):
        name, dialect = BOOKS[alias.lower()]
        plugin = sys.modules[f"plugins.{name}"]
        before = len(plugin.pages)
        command = f"{prefix}{alias} {child} {payload}"
        if forum:
            requests = await self.forum_update(command)
        else:
            requests = await self.stream.send(command, sender=sender)
        self.assertEqual(
            [request.message for request in requests], [f"{dialect} page"], command
        )
        # Each field is copied *inside* the callback, before returning to the SDK.
        # A matcher that temporarily rewrites the event or matches a normalized
        # string must not fool a later check of the mutable message object.
        self.assertEqual(
            plugin.pages[before:],
            [
                (
                    self.stream.next_id,
                    command,
                    command,
                    command,
                    command,
                    (prefix, payload),
                    f"page {payload}",
                    ("page", *payload.split(" ")),
                )
            ],
            command,
        )

    async def forum_update(self, command):
        from pyrogram import raw, utils

        stream = self.stream
        stream.next_id += 1
        root = 7
        parent = stream.next_id - 1
        self.assertGreater(parent, root)
        update = stream.telegram.command(
            stream.next_id, command, FORUM, parent=parent, top=root
        )
        offset = len(stream.telegram.sent)
        with patch.multiple(stream.primary, fetch_replies=False, fetch_topics=False):
            await asyncio.wait_for(await enqueue(stream, [update]), 10)
        requests = stream.telegram.sent[offset:]
        self.assertEqual(len(requests), 1, command)
        request = requests[0]
        self.assertIsInstance(request, raw.functions.messages.SendMessage)
        self.assertEqual(utils.get_peer_id(request.peer), FORUM)
        self.assertIsInstance(request.reply_to, raw.types.InputReplyToMessage)
        self.assertEqual(request.reply_to.reply_to_msg_id, root)
        self.assertIn(request.reply_to.top_msg_id, (None, root))
        return requests

    async def configure(self):
        for prefix in DEFAULTS:
            await self.reply(f"{prefix}remember default", "Remembered default")
        await self.page(",", "cards", "before set")
        await self.page("-", "notes", "before set")
        await self.manage("-prefix set ! .")

        for prefix in ("!", "."):
            await self.reply(f"{prefix}remember first", "Remembered first")
            await self.reply(f"{prefix}recall after", "Recall after first")
        for old in DEFAULTS:
            await self.reply(f"{old}remember stale")
            await self.reply(f"{old}recall stale")
            await self.reply(f"{old}time 0")
        await self.reply("xremember regexp-dot")
        self.assertEqual(self.services.sqlite["mixed.word"], "first")
        await self.page("!", "CaRdS", "A  line\n中 .!，-", child="PAge")
        await self.page(".", "NOTES", "A  line\n中 .!，-", child="pAgE")
        await self.reply("!pybook page original-name")
        await self.reply(".tlbook page original-name")

        # Literal custom listener patterns, and ordinary native SDK subscriptions,
        # continue to see exactly what the user typed.
        await self.reply(",literal intact", "Pyro literal intact")
        await self.reply("-literal intact", "Modify literal intact")
        await self.reply("!literal intact")
        await self.reply(".literal intact")
        await self.reply("notice literal !.", sender=PEER)
        for leaf in ("remember", "recall"):
            self.assertEqual(
                [row[2] for row in sys.modules[f"plugins.{leaf}"].notices],
                ["literal !."],
            )

        await self.reply("!stamp ambiguous")
        await self.reply("!modify:stamp owner", "Modify stamp owner")
        await self.reply("!pyro:stamp owner", "Pyro stamp owner")
        await self.authorization()
        await self.page("!", "cards", "Pyro forum", forum=True)
        await self.page(".", "notes", "Modify forum", forum=True)

        await self.manage("!prefix add !!")
        await self.page("!!", "cards", "longest matching prefix")
        await self.manage(".prefix add " + UNICODE_PREFIX)
        await self.page(UNICODE_PREFIX, "notes", "Unicode punctuation")
        await self.reply("※remember partial")
        await self.manage(UNICODE_PREFIX + "prefix remove .")
        await self.reply(".remember removed")
        await self.manage("!!prefix remove !")
        await self.reply("!remember removed")
        await self.reply("!!remember overlap", "Remembered overlap")
        await self.manage("!!prefix remove !!")
        await self.reply("!!remember removed")

        for invalid in ("remove " + UNICODE_PREFIX, "set"):
            await self.manage(f"{UNICODE_PREFIX}prefix {invalid}", invalid=True)
            await self.reply(
                f"{UNICODE_PREFIX}remember retained", "Remembered retained"
            )
            await self.reply("-remember unexpected-default")
        await self.manage(UNICODE_PREFIX + "prefix add !!")
        await self.reply(UNICODE_PREFIX + "remember durable", "Remembered durable")

    async def authorization(self):
        from pagermaid.group_manager import Permission, add_permission_for_user

        store = self.services.sqlite
        store["sudo_list"] = [PEER]
        store["sudo_enable"] = True
        add_permission_for_user(str(PEER), Permission("system.prefix"))
        # A denied change may produce an explanatory reply. Only the owner can
        # cause these changes in this fixture; verify the resulting live routes.
        for command in ("!prefix set -", "/prefix reset"):
            await self.stream.send(command, sender=PEER)
            await self.reply("-remember unauthorized")
            await self.reply("!remember secure", "Remembered secure")
            await self.reply(".recall secure", "Recall secure secure")

        await self.reply("/cards page denied", sender=PEER)
        await self.reply("/notes page denied", sender=PEER)
        await self.reply("/modify:stamp denied", sender=PEER)
        await self.reply("/pyro:stamp denied", sender=PEER)
        for subject in (PEER, STRANGER):
            for permission in ("plugins.page", "plugins.stamp"):
                add_permission_for_user(str(subject), Permission(permission))
        await self.page("/", "notes", "authorized", sender=PEER)
        await self.reply("/cards page still-denied", sender=PEER)
        await self.reply("/modify:stamp ok", "Modify stamp ok", sender=PEER)
        await self.reply("/pyro:stamp still-denied", sender=PEER)
        await self.reply("!modify:stamp owner-prefix", sender=PEER)
        await self.reply(".notes page owner-prefix", sender=PEER)
        await self.reply("/notes page unlisted", sender=STRANGER)
        await self.reply("/modify:stamp unlisted", sender=STRANGER)
        for permission in ("plugins_root.page", "plugins_root.stamp"):
            add_permission_for_user(str(PEER), Permission(permission))
        await self.page("/", "cards", "admin", sender=PEER)
        await self.reply("/pyro:stamp admin", "Pyro stamp admin", sender=PEER)
        await self.reply("/stamp ambiguous", sender=PEER)
        # A user may be granted the original parent command, never a new
        # permission just because its configured alias has a different spelling.
        await self.reply("/cards", sender=PEER)
        add_permission_for_user(str(PEER), Permission("plugins.cards"))
        await self.reply("/cards", sender=PEER)
        add_permission_for_user(str(PEER), Permission("plugins.pybook"))
        await self.reply("/cards", "Pyro book", sender=PEER)
        store["sudo_enable"] = False
        await self.reply("/modify:stamp disabled", sender=PEER)
        await self.reply("/cards page disabled", sender=PEER)
        store["sudo_enable"] = True

    async def restart(self):
        # No prefix value is injected into this boot. Only the first boot's
        # real management commands could have configured these routes.
        await self.reply("!!recall persisted", "Recall persisted durable")
        await self.page(UNICODE_PREFIX, "cards", "after reboot")
        await self.reply(
            "/modify:stamp persisted", "Modify stamp persisted", sender=PEER
        )
        for inactive in (*DEFAULTS, "!", ".", "※"):
            await self.reply(f"{inactive}remember inactive")
        self.assertEqual(self.services.sqlite["mixed.word"], "durable")
        await self.manage("!!prefix reset")
        for prefix in DEFAULTS:
            await self.reply(f"{prefix}remember reset", "Remembered reset")
            await self.reply(f"{prefix}recall reset", "Recall reset reset")
        for stale in ("!", ".", "!!", UNICODE_PREFIX):
            await self.reply(f"{stale}remember stale")
        await self.reply(",stamp reset", "Pyro stamp reset")
        await self.reply("，stamp reset", "Pyro stamp reset")
        await self.reply("-stamp reset", "Modify stamp reset")
        await self.page(",", "cards", "restored")
        await self.page("-", "notes", "restored")


if __name__ == "__main__":
    if sys.argv[1:] in (["--instance", "configure"], ["--instance", "restart"]):
        asyncio.run(LivePrefixes().instance(sys.argv[-1]))
    else:
        unittest.main()
