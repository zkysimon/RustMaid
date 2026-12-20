from pagermaid.common._sudo_peer import (
    describe_peer,
    from_msg_get_sudo_id,  # noqa: F401 - legacy plugin export
    resolve_id,
)
from pagermaid.dependence import get_sudo_list, sqlite, status_sudo
from pagermaid.enums import Client, Message
from pagermaid.enums.command import CommandHandler
from pagermaid.group_manager import (
    Permission,
    add_permission_for_group,
    add_permission_for_user,
    add_user_to_group,
    permissions,
    remove_permission_for_group,
    remove_permission_for_user,
    remove_user_from_group,
    rename_group,
)
from pagermaid.listener import listener
from pagermaid.utils import lang
from pagermaid.utils.bot_utils import edit_delete
from pagermaid.version import pgm_telethon as _telethon

if _telethon:
    from pagermaid.common._sudo_peer import Channel, User  # noqa: F401 - legacy plugin export


def _switch_text(key):
    text = f"__{lang(key)}__\n"
    if not get_sudo_list():
        text += f"**{lang('sudo_no_sudo')}**"
    return text


def _permission_name(row):
    prefix = "-" if row[2] == "ejection" else ""
    return f"{prefix}{row[1]}"


@listener(
    is_plugin=False,
    command="sudo",
    need_admin=True,
    parameters="{on|off|add|remove|gaddp|gaddu|gdelp|gdelu|glist|grename|uaddp|udelp|list}",
    description=lang("sudo_des"),
)
async def sudo_change(message: Message):
    """To enable or disable sudo of your userbot."""
    await edit_delete(message, lang("arg_error"))


sudo_change: "CommandHandler"


@sudo_change.sub_command(
    is_plugin=False,
    command="on",
    need_admin=True,
)
async def sudo_on(message: Message):
    if status_sudo():
        return await edit_delete(message, lang("sudo_has_enabled"))
    sqlite["sudo_enable"] = True
    return await message.edit(_switch_text("sudo_enable"))


@sudo_change.sub_command(
    is_plugin=False,
    command="off",
    need_admin=True,
)
async def sudo_off(message: Message):
    if status_sudo():
        del sqlite["sudo_enable"]
        return await message.edit(_switch_text("sudo_disable"))
    await edit_delete(message, lang("sudo_has_disabled"))


@sudo_change.sub_command(
    is_plugin=False,
    command="add",
    need_admin=True,
)
async def sudo_add(message: Message):
    peer_id = await resolve_id(message)
    members = get_sudo_list()
    if peer_id in members:
        return await edit_delete(message, f"__{lang('sudo_add')}__")
    add_user_to_group(str(peer_id), "default")
    sqlite["sudo_list"] = [*members, peer_id]
    key = "sudo_add" if peer_id > 0 else "sudo_add_chat"
    await message.edit(f"__{lang(key)}__")


@sudo_change.sub_command(
    is_plugin=False,
    command="remove",
    need_admin=True,
)
async def sudo_remove(message: Message):
    peer_id = await resolve_id(message)
    members = get_sudo_list()
    if peer_id not in members:
        return await edit_delete(message, f"__{lang('sudo_no')}__")
    members.remove(peer_id)
    sqlite["sudo_list"] = members
    key = "sudo_remove" if peer_id > 0 else "sudo_remove_chat"
    await message.edit(f"__{lang(key)}__")


@sudo_change.sub_command(
    is_plugin=False,
    command="list",
    need_admin=True,
)
async def sudo_list(client: Client, message: Message):
    members = get_sudo_list()
    if not members:
        return await edit_delete(message, f"__{lang('sudo_no_one')}__")
    lines = [f"**{lang('sudo_list')}**", ""]
    for peer_id in members.copy():
        subject = str(peer_id)
        try:
            deleted, label = await describe_peer(client, peer_id)
            if deleted:
                current = get_sudo_list()
                if peer_id in current:
                    current.remove(peer_id)
                    sqlite["sudo_list"] = current
                continue
            if label is not None:
                roles = " ".join(permissions.get_roles_for_user(subject))
                lines.append(f"• {label} - {roles}")
            for row in permissions.get_permissions_for_user(subject):
                lines.append(f"    • {_permission_name(row)}")
        except Exception:  # noqa: BLE001 - keep unresolved peers in the list
            roles = " ".join(permissions.get_roles_for_user(subject))
            lines.append(f"• `{peer_id}` - {roles}")
    await message.edit("\n".join(lines) + "\n")


def check_parameter_length(length: int, check_permission: bool):
    def decorator(func):
        async def wrapper(message: Message):
            if len(message.parameter) != length:
                return await edit_delete(message, lang("arg_error"))
            if check_permission:
                from_id = await resolve_id(message)
                if from_id not in get_sudo_list():
                    return await edit_delete(message, f"__{lang('sudo_no')}__")

            return await func(message)

        return wrapper

    return decorator


@sudo_change.sub_command(
    is_plugin=False,
    command="glist",
    need_admin=True,
)
@check_parameter_length(2, False)
async def sudo_glist(message: Message):
    group = message.parameter[1]
    rows = permissions.get_permissions_for_user(str(group))
    if not rows:
        return await edit_delete(message, f"__{lang('sudo_group_list')}__")
    items = "".join(f"  • `{_permission_name(row)}`\n" for row in rows)
    return await message.edit(f"**{group} {lang('sudo_group_list')}**\n\n{items}")


@sudo_change.sub_command(
    is_plugin=False,
    command="gaddu",
    need_admin=True,
)
@check_parameter_length(2, True)
async def sudo_gaddu(message: Message):
    from_id = await resolve_id(message)
    add_user_to_group(str(from_id), message.parameter[1])
    return await message.edit(lang("sudo_group_add_user"))


@sudo_change.sub_command(
    is_plugin=False,
    command="gdelu",
    need_admin=True,
)
@check_parameter_length(2, True)
async def sudo_gdelu(message: Message):
    from_id = await resolve_id(message)
    remove_user_from_group(str(from_id), message.parameter[1])
    return await message.edit(lang("sudo_group_del_user"))


@sudo_change.sub_command(
    is_plugin=False,
    command="uaddp",
    need_admin=True,
)
@check_parameter_length(2, True)
async def sudo_uaddp(message: Message):
    from_id = await resolve_id(message)
    add_permission_for_user(str(from_id), Permission(message.parameter[1]))
    return await message.edit(lang("sudo_user_add_per"))


@sudo_change.sub_command(
    is_plugin=False,
    command="udelp",
    need_admin=True,
)
@check_parameter_length(2, True)
async def sudo_udelp(message: Message):
    from_id = await resolve_id(message)
    remove_permission_for_user(str(from_id), Permission(message.parameter[1]))
    return await message.edit(lang("sudo_user_del_per"))


@sudo_change.sub_command(
    is_plugin=False,
    command="gaddp",
    need_admin=True,
)
@check_parameter_length(3, True)
async def sudo_gaddp(message: Message):
    add_permission_for_group(message.parameter[1], Permission(message.parameter[2]))
    return await message.edit(lang("sudo_group_add_per"))


@sudo_change.sub_command(
    is_plugin=False,
    command="gdelp",
    need_admin=True,
)
@check_parameter_length(3, True)
async def sudo_gdelp(message: Message):
    remove_permission_for_group(message.parameter[1], Permission(message.parameter[2]))
    return await message.edit(lang("sudo_group_del_per"))


@sudo_change.sub_command(
    is_plugin=False,
    command="grename",
    need_admin=True,
)
@check_parameter_length(3, True)
async def sudo_grename(message: Message):
    old_name = message.parameter[1]
    new_name = message.parameter[2]
    rename_group(old_name, new_name)
    await message.edit(lang("sudo_group_rename_per"))
