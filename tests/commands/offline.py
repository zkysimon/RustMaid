"""Import the deployed command modules with local substitutes for application services."""

import importlib
import sys
from pathlib import Path
from types import ModuleType, SimpleNamespace
from unittest.mock import AsyncMock, Mock


class CommandEnvironment:
    def __init__(self, root, profile):
        self.profile = profile
        self.config = SimpleNamespace(
            SILENT=True,
            alias_dict={},
            LOG=True,
            LOG_ID=-71,
            REGION="GB",
            LANGUAGE="en",
            DATE_FORM="%Y-%m-%d",
            TIME_FORM="%H:%M",
        )
        self.sqlite = {}
        self.help_messages = {}
        self.registrations = {}
        self.root = Path(root)
        self.saved = {}
        self.commands = {}

    def module(self, name, **fields):
        module = ModuleType(name)
        vars(module).update(fields)
        sys.modules[name] = module
        return module

    def listener(self, parent=(), **options):
        def register(function):
            key = (*parent, options.get("command", function.__name__))
            self.registrations[key] = options
            function.sub_command = lambda **kwargs: self.listener(key, **kwargs)
            return function

        return register

    def __enter__(self):
        self.saved = {
            name: sys.modules.pop(name)
            for name in list(sys.modules)
            if name == "pagermaid" or name.startswith("pagermaid.")
        }
        try:
            self.prepare()
            for name in (
                "account",
                "avoid",
                "backup",
                "clock",
                "help",
                "message",
                "prune",
                "status",
                "sudo",
            ):
                self.commands[name] = importlib.import_module(
                    f"pagermaid.modules.{name}"
                )
        except BaseException:
            self.__exit__(None, None, None)
            raise
        return self

    def prepare(self):
        if self.profile == "pyro":
            from pyrogram import Client
            from pyrogram.types import Message
        else:
            from telethon import TelegramClient as Client
            from telethon.tl.custom import Message
        for name in ("pagermaid", "pagermaid.common", "pagermaid.modules"):
            self.module(name, __path__=[str(self.root.joinpath(*name.split(".")))])
        self.module(
            "pagermaid.config",
            config={},
            Config=self.config,
            CONFIG_PATH=self.root / "test-config.yml",
        )
        self.module("pagermaid.enums", Client=Client, Message=Message)
        self.module("pagermaid.enums.command", CommandHandler=object)
        self.module("pagermaid.listener", listener=self.listener)
        self.module("pagermaid.static", help_messages=self.help_messages)
        self.module(
            "pagermaid.version",
            pgm_version="offline",
            pgm_pyrogram=self.profile == "pyro",
            pgm_telethon=self.profile == "modify",
        )
        utils = self.module(
            "pagermaid.utils",
            __path__=[str(self.root / "pagermaid/utils")],
            lang=str,
            execute=AsyncMock(),
        )
        utils.alias_command = importlib.import_module(
            "pagermaid.utils._config_utils"
        ).alias_command
        self.bot = self.module(
            "pagermaid.utils.bot_utils",
            log=AsyncMock(),
            edit_delete=AsyncMock(),
            upload_attachment=AsyncMock(),
        )
        self.module(
            "pagermaid.dependence",
            sqlite=self.sqlite,
            get_sudo_list=lambda: list(self.sqlite.get("sudo_list", [])),
            status_sudo=lambda: self.sqlite.get("sudo_enable", False),
        )
        self.groups = self.module(
            "pagermaid.group_manager",
            Permission=str,
            permissions=Mock(),
            enforce_permission=lambda uid, permission: (
                uid == 43 and permission == "allowed"
            ),
            **{
                name: Mock()
                for name in (
                    "add_user_to_group",
                    "remove_user_from_group",
                    "add_permission_for_group",
                    "remove_permission_for_group",
                    "add_permission_for_user",
                    "remove_permission_for_user",
                    "rename_group",
                )
            },
        )
        self.module(
            "pagermaid.utils.listener",
            from_self=lambda m: m.owner,
            from_msg_get_sudo_uid=lambda m: 43,
        )
        self.module("pagermaid.common.alias", AliasManager=Mock)
        self.module("pagermaid.common.reload", reload_all=AsyncMock())
        self.module("pagermaid.common.status", get_status=AsyncMock())

    def __exit__(self, *exc):
        for name in list(sys.modules):
            if name == "pagermaid" or name.startswith("pagermaid."):
                del sys.modules[name]
        sys.modules.update(self.saved)


def event(**fields):
    message = SimpleNamespace(
        id=30,
        chat_id=14,
        chat=SimpleNamespace(id=14, has_protected_content=False),
        message_thread_id=3,
        arguments="",
        parameter=[],
        reply_to_message=None,
        reply_to_msg_id=None,
        get_reply_message=AsyncMock(return_value=None),
        delete=AsyncMock(),
        safe_delete=AsyncMock(),
        respond=AsyncMock(),
        owner=False,
    )
    vars(message).update(fields)
    message.edit = AsyncMock(return_value=message)
    return message


async def history(items):
    for item in items:
        yield item
