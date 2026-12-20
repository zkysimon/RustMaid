"""Command registration and invocation shared by the two native dispatchers."""

import asyncio
from contextlib import asynccontextmanager
from dataclasses import dataclass
from threading import RLock
from time import gmtime, strftime

from pagermaid.enums.command import CommandHandler
from pagermaid.group_manager import Permission
from pagermaid.hook import HookRunner
from pagermaid.static import all_permissions, help_messages, read_context
from pagermaid.utils import alias_command, lang
from pagermaid.utils.listener import get_permission_name
from pagermaid_compat import kernel, prefixes


def _case_insensitive(pattern):
    if not isinstance(pattern, str) or pattern.startswith("(?i)"):
        return pattern
    return f"(?i){pattern}"


# Command aliases share one help catalog. Two legacy plugins can legitimately use
# the same command on different owner prefixes. Qualified sudo commands disambiguate.
_claims = kernel.new_namespaces()
_help = {}
_help_lock = RLock()


@dataclass
class _Usage:
    dialect: str
    command: str
    before: str
    after: str
    entry: dict

    def invocation(self, prefix, scope):
        key = prefix if prefix in prefixes.DEFAULTS else "/"
        qualifier = ""
        if scope != "app" and not kernel.accepts_sudo(
            _claims, self.command.casefold(), scope, key
        ):
            qualifier = f"{scope}:"
        return f"{prefix}{qualifier}{self.command}"

    def refresh(self, scope):
        prefix = prefixes.preferred(self.dialect)
        command = self.invocation(prefix, scope)
        values = prefixes.current()
        # A longer configured prefix can shadow the start of this command or
        # its qualifier. The longest configured prefix is always unambiguous.
        if any(len(p) > len(prefix) and command.startswith(p) for p in values):
            command = self.invocation(max(values, key=len), scope)
        self.entry["use"] = f"{self.before}{command}{self.after}"


def refresh_prefix_help():
    """Refresh the same public dictionaries plugins and the web API already hold."""
    with _help_lock:
        for entries in _help.values():
            for scope, usage in entries.items():
                usage.refresh(scope)


def clear_registrations():
    global _claims
    with _help_lock:
        _claims = kernel.new_namespaces()
        _help.clear()
    _owners.clear()


@dataclass(frozen=True)
class Registration:
    command: str | None
    parent: str | None
    disallow_alias: bool
    allow_parent: bool
    priority: int
    permission: str
    pattern: object
    sudo_pattern: object
    block_process: bool
    diagnostics: bool
    route_name: str
    scope: str

    @classmethod
    def from_options(cls, options, prefix_pattern):
        command = options.get("command")
        parent = options.get("__parent_command")
        disallow_alias = options.get("disallow_alias", False)
        is_plugin = options.get("is_plugin", True)
        need_admin = options.get("need_admin", False)
        priority = options.get("priority", 50)
        if not 0 <= priority <= 100:
            raise ValueError("Priority must be between 0 and 100.")
        if is_plugin and priority == 0:
            priority = 1
        elif not is_plugin and need_admin:
            priority = 0

        dialect = "modify" if prefix_pattern in ("modify", "-") else "pyro"
        scope = dialect if is_plugin else "app"
        block_process = options.get("block_process", False)
        name = ""
        pattern = sudo_pattern = _case_insensitive(options.get("pattern"))
        if command is not None:
            name = (
                alias_command(command, disallow_alias)
                if parent is None
                else f"{parent} {command}"
            )
            if parent is None and name in help_messages:
                entries = _help.get(name, {})
                usage = entries.get(scope) or entries.get("app")
                conflict = usage.entry if usage else None
                if not entries or scope == "app":
                    conflict = help_messages[name]
                if conflict:
                    if conflict["priority"] <= priority:
                        raise ValueError(
                            f'{lang("error_prefix")} {lang("command")} "{command}" {lang("has_reg")}'
                        )
                    block_process = True
            pattern = prefixes.OwnerPattern(name, scope)
            sudo_prefix = "/" if not is_plugin else rf"/(?:{dialect}:)?"
            sudo_pattern = rf"(?i)^({sudo_prefix})(?:{name})(?: |$)([\s\S]*)"

        return cls(
            command=command,
            parent=parent,
            disallow_alias=disallow_alias,
            allow_parent=options.get("allow_parent", False),
            priority=priority,
            permission=get_permission_name(is_plugin, need_admin, command),
            pattern=pattern,
            sudo_pattern=sudo_pattern,
            block_process=block_process,
            diagnostics=options.get("diagnostics", True),
            route_name=name,
            scope=scope,
        )

    def accepts_sudo(self, dialect, text):
        if not self.command:
            return True
        key = prefixes.ownership_key(text)
        return key is not None and kernel.accepts_sudo(
            _claims, self.route_name.casefold(), dialect, key
        )

    def publish_help(self, options, prefix):
        description = options.get("description")
        with _help_lock:
            if self.command:
                kernel.claim(_claims, self.route_name.casefold(), self.scope)
            if self.parent is not None or self.command is None:
                return
            key = alias_command(self.command)
            entries = _help.setdefault(key, {})
            if description is not None:
                dialect = "modify" if prefix in ("modify", "-") else "pyro"
                parameters = options.get("parameters") or ""
                entry = {"permission": self.permission, "priority": self.priority}
                entries[self.scope] = _Usage(
                    dialect,
                    self.route_name,
                    f"**{lang('use_method')}:** `",
                    f" {parameters}`\n**{lang('need_permission')}:** `{self.permission}`\n{description}",
                    entry,
                )
                all_permissions.append(Permission(self.permission))
            for scope, usage in entries.items():
                usage.refresh(scope)
                if len(entries) > 1:
                    help_messages[f"{scope}:{key}"] = usage.entry
            if entries:
                help_messages[key] = next(iter(entries.values())).entry

    def wrap(self, function):
        name = None
        if self.command and self.parent is None:
            name = alias_command(self.command, self.disallow_alias)
        return CommandHandler(function, name)

    def set_arguments(self, message, get_match, skip_parent_arguments=False):
        try:
            arguments = get_match().group(2)
            parameter, arguments = kernel.split_arguments(
                arguments, self.command if self.parent is not None else None
            )
            if skip_parent_arguments and len(arguments) > 0:
                return False
            message.parameter = parameter
            message.arguments = arguments
        except BaseException:  # noqa: BLE001 - optional plugin regex capture
            message.parameter = None
            message.arguments = None
        return True

    async def invoke(self, callback, message, *native_args):
        command = self.parent or self.command
        sub_command = self.command if self.parent else None
        if self.command:
            await HookRunner.command_pre(message, command, sub_command)
        await callback(*native_args, message)
        if self.command:
            await HookRunner.command_post(message, command, sub_command)

    @property
    def stops_after(self):
        return self.block_process or (self.parent and not self.allow_parent)


# Plugins import this lock from pagermaid.listener to remove their own entry.
# Keep the public value True and track who may release it separately.
_lock = asyncio.Lock()
_owners = {}


async def clear_abandoned_context():
    async with _lock:
        for key in read_context.keys() - _owners.keys():
            read_context.pop(key, None)


async def _release_message(key, owner):
    # A cancelled handler still owes a release. If another task holds the lock,
    # defer cancellation until we have checked whether this is still our entry.
    cancellation = None
    while True:
        try:
            await _lock.acquire()
            break
        except asyncio.CancelledError as exc:
            cancellation = exc
    try:
        if _owners.get(key) is owner:
            del _owners[key]
            read_context.pop(key, None)
    finally:
        _lock.release()
    if cancellation is not None:
        raise cancellation


@asynccontextmanager
async def active_message(key):
    owner = None
    async with _lock:
        if key not in read_context:
            owner = object()
            _owners[key] = owner
            read_context[key] = True
    try:
        yield owner is not None
    finally:
        if owner is not None:
            await _release_message(key, owner)


def format_report(chat_id, user_id, content, exc, trace):
    return (
        f"# Generated: {strftime('%H:%M %d/%m/%Y', gmtime())}. \n"
        f"# ChatID: {chat_id}. \n"
        f"# UserID: {user_id}. \n"
        f"# Message: \n-----BEGIN TARGET MESSAGE-----\n{content}\n-----END TARGET MESSAGE-----\n"
        f"# Traceback: \n-----BEGIN TRACEBACK-----\n{trace}\n-----END TRACEBACK-----\n"
        f'# Error: "{exc}". \n'
    )
