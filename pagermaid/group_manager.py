import re
from logging import CRITICAL
from pathlib import Path
from shutil import copyfile
from typing import List  # noqa: UP035 - public v1.5 return annotation

import casbin

from pagermaid import module_dir
from pagermaid.static import all_permissions

_assets = Path(module_dir) / "assets"
_policy = Path("data/gm_policy.csv")
if not _policy.exists():
    copyfile(_assets / "gm_policy.csv", _policy)

_model = Path("pagermaid/assets/gm_model.conf")
if not _model.is_file():
    _model = _assets / "gm_model.conf"
permissions = casbin.Enforcer(str(_model), str(_policy))
permissions.logger.setLevel(CRITICAL)


class Permission:
    def __init__(self, name: str):
        self.enable = not name.startswith("-")
        self.name = name.removeprefix("-")
        parts = self.name.split(".", 2)
        self.root = parts[0]
        self.sub = parts[1] if len(parts) > 1 else ""
        self.act = "access" if self.enable else "ejection"


def enforce_permission(user: int, permission: str):
    parts = permission.split(".")
    if len(parts) != 2:
        raise ValueError("Invalid permission format")
    subject = str(user)
    granted = permissions.enforce(subject, parts[0], "access") or permissions.enforce(
        subject, permission, "access"
    )
    return bool(granted and not permissions.enforce(subject, permission, "ejection"))


def parse_pen(pen: Permission) -> List[Permission]:  # noqa: UP006
    if pen.name.count("*") != 1:
        raise ValueError("Invalid permission format")
    if pen.root not in ("modules", "system", "plugins", "plugins_root"):
        raise ValueError("Wildcard not allowed in root name")
    # Legacy policies use regular-expression fragments on either side of '*'.
    pattern = re.compile(pen.sub.replace("*", r"([\s\S]*)"))
    matches = []
    for registered in all_permissions:
        if (
            registered.root == pen.root
            and pattern.search(registered.sub)
            and registered not in matches
        ):
            matches.append(registered)
    if not matches:
        raise ValueError("No permission found")
    return matches


def add_user_to_group(user: str, group: str):
    if group not in permissions.get_roles_for_user(user):
        permissions.add_role_for_user(user, group)
        permissions.save_policy()


def remove_user_from_group(user: str, group: str):
    if group in permissions.get_roles_for_user(user):
        permissions.delete_role_for_user(user, group)
        permissions.save_policy()


def _change_permissions(subject, permission, change):
    entries = parse_pen(permission) if "*" in permission.name else [permission]
    for entry in entries:
        change(subject, entry.name, permission.act, "allow")
    permissions.save_policy()


def add_permission_for_group(group: str, permission: Permission):
    _change_permissions(group, permission, permissions.add_policy)


def remove_permission_for_group(group: str, permission: Permission):
    _change_permissions(group, permission, permissions.remove_policy)


def add_permission_for_user(user: str, permission: Permission):
    _change_permissions(user, permission, permissions.add_permission_for_user)


def remove_permission_for_user(user: str, permission: Permission):
    _change_permissions(user, permission, permissions.delete_permission_for_user)


def rename_group(old_group: str, new_group: str):
    if old_group == new_group:
        return
    for user in permissions.get_users_for_role(old_group):
        permissions.add_role_for_user(user, new_group)
        permissions.delete_role_for_user(user, old_group)
    for _, permission, action, effect in permissions.get_filtered_policy(0, old_group):
        permissions.add_policy(new_group, permission, action, effect)
        permissions.remove_policy(old_group, permission, action, effect)
    permissions.save_policy()
