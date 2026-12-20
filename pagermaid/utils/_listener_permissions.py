"""Permission rules common to both native listener filters."""


def get_permission_name(is_plugin: bool, need_admin: bool, command: str) -> str:
    """Get permission name."""
    if is_plugin:
        namespace = "plugins_root" if need_admin else "plugins"
    else:
        namespace = "system" if need_admin else "modules"
    return f"{namespace}.{command}"


def sudo_principal(sender_id, members, get_chat_id):
    """Prefer a listed sender, then a listed chat. Never grant on an unlisted ID."""
    if sender_id in members:
        return sender_id
    chat_id = get_chat_id()
    if chat_id in members:
        return chat_id
    return None
