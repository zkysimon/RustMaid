"""The help module."""

from html import escape
from os import listdir

from pagermaid.common._help_format import (
    ALIAS_OPTIONS,
    HELP_PREFIX,  # noqa: F401 - legacy export
    command_example,
    edit_options,  # noqa: F401 - legacy export
)
from pagermaid.common.alias import AliasManager
from pagermaid.common.reload import reload_all
from pagermaid.config import CONFIG_PATH, Config
from pagermaid.enums import Message
from pagermaid.group_manager import enforce_permission
from pagermaid.listener import listener
from pagermaid.static import help_messages
from pagermaid.utils import lang
from pagermaid.utils.listener import from_msg_get_sudo_uid, from_self
from pagermaid.version import pgm_pyrogram as _pyrogram

if _pyrogram:
    from pagermaid.common._help_format import LinkPreviewOptions, ParseMode


_BUILT_INS = frozenset(
    [
        "username",
        "name",
        "pfp",
        "bio",
        "rmpfp",
        "profile",
        "block",
        "unblock",
        "ghost",
        "deny",
        "convert",
        "caption",
        "ocr",
        "highlight",
        "time",
        "translate",
        "tts",
        "google",
        "animate",
        "teletype",
        "widen",
        "owo",
        "flip",
        "rng",
        "aaa",
        "tuxsay",
        "coin",
        "help",
        "lang",
        "alias",
        "id",
        "uslog",
        "log",
        "re",
        "leave",
        "hitokoto",
        "apt",
        "prune",
        "selfprune",
        "yourprune",
        "del",
        "genqr",
        "parseqr",
        "sb",
        "sysinfo",
        "status",
        "stats",
        "speedtest",
        "connection",
        "pingdc",
        "ping",
        "topcloud",
        "s",
        "sticker",
        "sh",
        "restart",
        "trace",
        "chat",
        "update",
    ]
)


async def _show_usage(message, entry):
    usage = str(entry["use"])
    heading = f"**{lang('use_method')}:** `"
    first, newline, rest = usage.partition("\n")
    if not first.startswith(heading) or not first.endswith("`"):
        # A plugin may supply its own text and formatting.
        await message.edit(usage)
        return

    # The registry supplies the live, alias- and dialect-aware invocation.
    # Escape the code span for Pyrogram's default Markdown-then-HTML parser.
    example = escape(first[len(heading) : -1], quote=False).replace("`", "&#96;")
    await message.edit(
        f"{heading}{example}`{newline}{rest}", parse_mode=ParseMode.DEFAULT
    )


async def _show_help(message, *, raw):
    def visible(command):
        return from_self(message) or enforce_permission(
            from_msg_get_sudo_uid(message), help_messages[command]["permission"]
        )

    if message.arguments:
        command = message.arguments
        if command not in help_messages:
            text = lang("arg_error")
        elif visible(command):
            await _show_usage(message, help_messages[command])
            return
        else:
            text = lang("help_no_permission")
        await message.edit(text)
        return

    commands = [command for command in sorted(help_messages) if visible(command)]
    if not raw:
        commands = [
            item for item in commands if str(item) not in _BUILT_INS
        ] or commands
    listing = f"<b>{escape(lang('help_list'))}:</b>\n" + ", ".join(
        f"<code>{escape(command)}</code>" for command in commands
    )
    example = escape(f"{command_example(message, 'help')} <{lang('command')}>")
    hint = f'<b>{escape(lang("help_send"))} "{example}" {escape(lang("help_see"))}</b>'
    links = f'<a href="https://t.me/PagerMaid_Modify">{escape(lang("help_source"))}</a>'
    if not raw:
        links += (
            f' <a href="https://index.xtaolabs.com/">{escape(lang("help_plugin"))}</a>'
            f' <a href="https://wiki.xtaolabs.com/">{escape(lang("help_module"))}</a>'
        )
    separator = " " if raw else "\n"
    await message.edit(
        f"{listing}\n{hint}{separator}{links}",
        parse_mode=ParseMode.HTML,
        link_preview_options=LinkPreviewOptions(is_disabled=True),
    )


@listener(
    is_plugin=False,
    command="help",
    description=lang("help_des"),
    parameters=f"<{lang('command')}>",
)
async def help_command(message: Message):
    await _show_help(message, raw=False)


@listener(
    is_plugin=False,
    command="help_raw",
    description=lang("help_des"),
    parameters=f"<{lang('command')}>",
)
async def help_raw_command(message: Message):
    await _show_help(message, raw=True)


@listener(
    is_plugin=False, command="lang", need_admin=True, description=lang("lang_des")
)
async def lang_change(message: Message):
    requested = message.arguments
    languages = [
        name[:-4] for name in listdir("languages/built-in") if name.endswith(".yml")
    ]
    if requested not in languages:
        await message.edit(
            f"{lang('lang_current_lang')} {Config.LANGUAGE}\n\n"
            f"{lang('lang_all_lang')}{'，'.join(languages)}"
        )
        return
    config = CONFIG_PATH.read_text(encoding="utf-8")
    config = config.replace(
        f'application_language: "{Config.LANGUAGE}"',
        f'application_language: "{requested}"',
    )
    CONFIG_PATH.write_text(config, encoding="utf-8")
    await message.edit(f"{lang('lang_change_to')} {requested}, {lang('lang_reboot')}")
    await reload_all()


@listener(
    is_plugin=False,
    command="alias",
    **ALIAS_OPTIONS,
    disallow_alias=True,
    need_admin=True,
    description=lang("alias_des"),
    parameters="{list|del|set} <source> <to>",
)
async def alias_commands(message: Message):
    manager = AliasManager()
    args = message.parameter
    if not args:
        await message.edit(lang("arg_error"))
        return
    if len(args) == 1:
        text = lang("alias_no")
        if manager.alias_list:
            text = lang("alias_list") + "\n\n" + manager.get_all_alias_text()
        await message.edit(text)
        return
    if len(args) == 2:
        try:
            manager.delete_alias(args[1])
        except KeyError:
            await message.edit(lang("alias_no_exist"))
            return
    elif len(args) == 3:
        if args[2] in help_messages:
            await message.edit(lang("alias_exist"))
            return
        manager.add_alias(args[1], args[2])
    else:
        return
    await message.edit(lang("alias_success"))
    await reload_all()
