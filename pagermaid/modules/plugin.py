"""PagerMaid module to manage plugins."""

import contextlib  # noqa: F401 - historical export
from html import escape
from os import path, remove, sep  # noqa: F401 - path is a historical export
from os.path import exists
from pathlib import Path
from re import IGNORECASE, search
from shutil import (
    copyfile,
    move,  # noqa: F401 - historical public import
)
from tempfile import TemporaryDirectory
from typing import TYPE_CHECKING

from pyrogram.enums import ParseMode

from pagermaid.common import _plugin_backend
from pagermaid.common._help_format import command_example
from pagermaid.common.plugin import (
    PluginRemote,
    _replace_file,
    _valid_plugin_name,
    plugin_manager,
    plugin_remote_manager,
)
from pagermaid.common.reload import reload_all
from pagermaid.enums import Message
from pagermaid.listener import listener
from pagermaid.static import working_dir
from pagermaid.utils import lang
from pagermaid.utils.bot_utils import log, upload_attachment

I = IGNORECASE  # Historical public import.

if TYPE_CHECKING:
    from pagermaid.enums.command import CommandHandler

if hasattr(_plugin_backend, "LinkPreviewOptions"):
    LinkPreviewOptions = _plugin_backend.LinkPreviewOptions


def _plugin_path(name):
    if not _valid_plugin_name(name):
        raise ValueError("Expected a plugin filename")
    return Path(working_dir, "plugins", f"{name}.py")


def remove_plugin(name):
    if plugin_manager.remove_plugin(name):
        return
    plugin_manager._save_install(name, None)


def move_plugin(file_path):
    source = Path(file_path)
    if not _valid_plugin_name(source.name):
        raise ValueError("Expected a plugin filename")
    if source.name.endswith((".py", ".py.disabled")):
        plugin_manager.install_attachment(
            source, plugin_manager.catalog_sources()[0][1]
        )
        return
    destination = Path(working_dir, "plugins", source.name)
    if source.resolve() != destination.resolve():
        _replace_file(destination, source.read_bytes())
        source.unlink()


@listener(
    is_plugin=False,
    outgoing=True,
    command="apt",
    need_admin=True,
    diagnostics=False,
    description=lang("apt_des"),
    parameters=lang("apt_parameters"),
)
async def plugin(message: Message):
    await message.edit(lang("arg_error"))


plugin: "CommandHandler"


def _subcommand(name):
    return plugin.sub_command(
        is_plugin=False, outgoing=True, command=name, need_admin=True, diagnostics=False
    )


def _apt_title():
    return f"<b>{lang('apt_name')}</b>\n\n"


@_subcommand("install")
async def plugin_install(message: "Message"):
    if not message.parameter:
        await message.edit(lang("arg_error"))
        return
    names = message.parameter[1:]
    if not names:
        file_path = await plugin_manager.download_from_message(message)
        if file_path is None:
            await message.edit(lang("apt_no_py"))
            return
        # The prefix supplies the legacy dialect for an unmarked attachment.
        dialect = "modify" if _plugin_backend.command_prefix(message) == "-" else "pyro"
        name = plugin_manager.install_attachment(file_path, dialect)
        await message.edit(
            f"{_apt_title()}{lang('apt_plugin')} {name} {lang('apt_installed')}",
            **_plugin_backend.edit_options("html"),
        )
        await log(f"{lang('apt_install_success')} {name}.")
        await reload_all()
        return

    await plugin_manager.load_remote_plugins()
    message = await message.edit(lang("apt_processing"))
    installed, failed, current = [], [], []
    for name in names:
        if plugin_manager.get_remote_plugin(name) is None:
            failed.append(name)
            continue
        if plugin_manager.get_local_plugin(
            name
        ) and not plugin_manager.plugin_need_update(name):
            current.append(name)
            continue
        try:
            success = await plugin_manager.install_remote_plugin(name)
        except Exception:  # noqa: BLE001 - report each failed install separately
            success = False
        if success:
            installed.append(name)
        else:
            failed.append(name)
    text = _apt_title()
    if installed:
        text += f"{lang('apt_install_success')} : {', '.join(installed)}\n"
    if failed:
        text += f"{lang('apt_not_found')} {', '.join(failed)}\n"
    if current:
        text += f"{lang('apt_no_update')} {', '.join(current)}\n"
    await log(text)
    await message.edit(text, **_plugin_backend.edit_options("html"))
    if installed:
        await reload_all()


@_subcommand("remove")
async def plugin_remove(message: "Message"):
    if len(message.parameter) != 2:
        await message.edit(lang("arg_error"))
        return
    name = message.parameter[1]
    if not plugin_manager.remove_plugin(name):
        await message.edit(lang("arg_error" if "/" in name else "apt_not_exist"))
        return
    await message.edit(f"{lang('apt_remove_success')} {name}")
    await log(f"{lang('apt_remove')} {name}.")
    await reload_all()


@_subcommand("status")
async def plugin_status(message: "Message"):
    if len(message.parameter) != 1:
        await message.edit(lang("arg_error"))
        return
    active, failed, disabled = plugin_manager.get_plugins_status()
    running_names = ", ".join(active) or f"`{lang('apt_no_running_plugins')}`"
    disabled_names = (
        ", ".join(p.name for p in disabled) or f"`{lang('apt_no_disabled_plugins')}`"
    )
    failed_names = (
        ", ".join(p.name for p in failed) or f"`{lang('apt_no_load_failed_plugins')}`"
    )
    text = (
        f"**{lang('apt_plugin_list')}**\n"
        f"{lang('apt_plugin_running')}: {running_names}\n"
        f"{lang('apt_plugin_disabled')}: {disabled_names}\n"
        f"{lang('apt_plugin_failed')}: {failed_names}"
    )
    await message.edit(text, **_plugin_backend.edit_options("md"))


async def _change_status(message, change, label):
    if len(message.parameter) != 2:
        await message.edit(lang("arg_error"))
        return
    name = message.parameter[1]
    if not change(name):
        await message.edit(lang("apt_not_exist"))
        return
    await message.edit(f"{lang('apt_plugin')} {name} {lang(label)}")
    await log(f"{lang(label)} {name}.")
    await reload_all()


@_subcommand("enable")
async def plugin_enable(message: "Message"):
    await _change_status(message, plugin_manager.enable_plugin, "apt_enable")


@_subcommand("disable")
async def plugin_disable(message: "Message"):
    await _change_status(message, plugin_manager.disable_plugin, "apt_disable")


@_subcommand("upload")
async def plugin_upload(message: "Message"):
    if len(message.parameter) != 2:
        await message.edit(lang("arg_error"))
        return
    name = message.parameter[1]
    if local := plugin_manager.get_local_plugin(name):
        name = local.name
    if not _valid_plugin_name(name):
        await message.edit(lang("apt_not_exist"))
        return
    source = _plugin_path(name)
    if not source.is_file():
        source = source.with_suffix(".py.disabled")
    if not source.is_file():
        await message.edit(lang("apt_not_exist"))
        return

    reply = await _plugin_backend.get_reply(message)
    chat_id, options = _plugin_backend.upload_destination(message)
    with TemporaryDirectory() as directory:
        # Telegram should get name.py even when uploading a disabled plugin.
        attachment = Path(directory, f"{name}.py")
        copyfile(source, attachment)
        await message.edit(lang("apt_uploading"))
        await upload_attachment(
            str(attachment),
            chat_id,
            reply.id if reply else None,
            thumb=f"pagermaid{sep}assets{sep}logo.jpg",
            caption=f"{_apt_title()}{_plugin_backend.PROFILE_NAME} {name} plugin.",
            **options,
        )
    await message.safe_delete()


@_subcommand("update")
async def plugin_update(message: "Message"):
    if not exists(Path(working_dir, "plugins", "version.json")):
        await message.edit(lang("apt_why_not_install_a_plugin"))
        return
    await plugin_manager.load_remote_plugins()
    updated = [p.name for p in await plugin_manager.update_all_remote_plugin()]
    if not updated:
        await message.edit(
            _apt_title() + lang("apt_loading_from_online_but_nothing_need_to_update"),
            **_plugin_backend.edit_options("html"),
        )
        return
    message = await message.edit(lang("apt_loading_from_online_and_updating"))
    await message.edit(
        _apt_title() + lang("apt_reading_list") + "\n" + "、".join(updated),
        **_plugin_backend.edit_options("html"),
    )
    await reload_all()


@_subcommand("search")
async def plugin_search(message: "Message"):
    if len(message.parameter) != 2:
        await message.edit(
            lang("apt_search_no_name" if len(message.parameter) == 1 else "arg_error")
        )
        return
    await plugin_manager.load_remote_plugins()
    pattern = message.parameter[1]
    matches = [
        f"`{p.catalog_name}` / `{p.version}`\n  {p.des_short}"
        for p in plugin_manager.remote_plugins
        if search(pattern, p.catalog_name, IGNORECASE)
    ]
    if not matches:
        await message.edit(lang("apt_search_not_found"))
        return
    await message.edit(
        f"{lang('apt_search_result_hint')}:\n\n" + "\n\n".join(matches),
        **_plugin_backend.edit_options("md"),
    )


@_subcommand("show")
async def plugin_show(message: "Message"):
    if len(message.parameter) == 1:
        await message.edit(lang("apt_search_no_name"))
    if len(message.parameter) != 2:
        return
    await plugin_manager.load_remote_plugins()
    item = plugin_manager.get_remote_plugin(message.parameter[1])
    if item is None:
        await message.edit(lang("apt_search_not_found"))
        return
    support = lang(
        "apt_search_supporting" if item.supported else "apt_search_not_supporting"
    )
    await message.edit(
        f"{lang('apt_plugin_name')}:`{item.catalog_name}`\n"
        f"{lang('apt_plugin_ver')}:`Ver  {item.version}`\n"
        f"{lang('apt_plugin_source')}: [{item.dialect}] {item.remote_source}\n"
        f"{lang('apt_plugin_section')}:`{item.section}`\n"
        f"{lang('apt_plugin_maintainer')}:`{item.maintainer}`\n"
        f"{lang('apt_plugin_size')}:`{item.size}`\n"
        f"{lang('apt_plugin_support')}:{support}\n"
        f"{lang('apt_plugin_des_short')}:{item.des_short}",
        **_plugin_backend.edit_options("md"),
    )


@_subcommand("list")
async def plugin_list(message: "Message"):
    await plugin_manager.load_remote_plugins()
    plugins = sorted(plugin_manager.remote_plugins, key=lambda item: item.name)
    if not plugins:
        await message.edit(lang("apt_search_not_found"))
        return
    try:
        page = int(message.parameter[1]) if len(message.parameter) > 1 else 1
    except ValueError:
        await message.edit(lang("arg_error"))
        return

    page_size = 15
    pages = (len(plugins) + page_size - 1) // page_size
    if not 1 <= page <= pages:
        page = 1
    active, failed, disabled = plugin_manager.get_plugins_status()
    icons = {p.name: "🔴" for p in failed}
    icons.update({p.name: "🔘" for p in disabled})
    icons.update(dict.fromkeys(active, "🟢"))
    start = (page - 1) * page_size
    text = f"<b>{escape(lang('apt_plugin_list'))} ({page}/{pages})</b>\n\n<blockquote expandable>"
    for item in plugins[start : start + page_size]:
        icon = (
            icons.get(item.name, "⚪️")
            if plugin_manager.is_installed_source(item)
            else "⚪️"
        )
        text += f"{icon} <code>{escape(item.catalog_name)}</code>\n  · {escape(item.des_short)}\n"
    example = f"{command_example(message, 'apt')} list {page % pages + 1}"
    hint = lang("apt_plugin_list_des").format(command=f"<code>{escape(example)}</code>")
    text += (
        f"\n🟢: {lang('apt_plugin_running')}, 🔘: {lang('apt_disable')},  "
        f"🔴: {lang('apt_plugin_failed')}, ⚪️: {lang('apt_plugin_not_installed')}.\n"
        f"</blockquote>\n{hint}"
    )
    await message.edit(text, parse_mode=ParseMode.HTML)


@_subcommand("export")
async def plugin_export(message: "Message"):
    if not exists(Path(working_dir, "plugins", "version.json")):
        await message.edit(lang("apt_why_not_install_a_plugin"))
        return
    progress = await message.edit(lang("stats_loading"))
    names = [
        f"{plugin_manager.installed_dialect(name)}:{name}"
        for name, version in plugin_manager.version_map.items()
        if version
    ]
    if names:
        install = f"{command_example(message, 'apt')} install"
        await progress.edit(
            f"{install} " + " ".join(names), parse_mode=ParseMode.DISABLED
        )
    else:
        await progress.edit(lang("apt_why_not_install_a_plugin"))


@listener(
    is_plugin=False,
    outgoing=True,
    command="apt_source",
    need_admin=True,
    description=lang("apt_source_des"),
    parameters=lang("apt_source_parameters"),
)
async def apt_source(message: Message):
    if not message.parameter:
        remotes = {remote.url: remote for remote in plugin_remote_manager.get_remotes()}
        rows = []
        for url, dialect in plugin_manager.catalog_sources():
            remote = remotes.get(url) or PluginRemote(
                url=url, status=url not in plugin_manager.unavailable_sources
            )
            rows.append(f"[{dialect}] {remote.text}")
        await message.edit(
            f"{lang('apt_source_header')}\n\n" + "\n".join(rows),
            **_plugin_backend.preview_options(),
        )
        return
    args = message.parameter
    if len(args) == 2:
        action, url = args
        dialect = None
    elif len(args) == 3 and args[0] == "add" and args[2] in ("pyro", "modify"):
        action, url, dialect = args
    else:
        await message.edit(lang("arg_error"))
        return
    if not url.endswith("/"):
        url += "/"
    if action == "add":
        try:
            valid = await plugin_manager.fetch_remote_url(url)
        except Exception:  # noqa: BLE001 - an unreadable catalog is invalid
            valid = False
        if not valid:
            await message.edit(lang("apt_source_add_invalid"))
            return
        changed = plugin_remote_manager.add_remote(url, dialect=dialect)
        key = "apt_source_add_success" if changed else "apt_source_add_failed"
    elif action == "del":
        changed = plugin_remote_manager.remove_remote(url)
        key = "apt_source_del_success" if changed else "apt_source_del_failed"
    else:
        await message.edit(lang("arg_error"))
        return
    await message.edit(lang(key))
    if changed:
        await plugin_manager.load_remote_plugins(enable_cache=False)
