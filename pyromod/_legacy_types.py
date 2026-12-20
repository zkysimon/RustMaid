"""Plugin-facing Pyrogram 2.0.106 names for types merged or renamed in TeamPGM."""

from dis import get_instructions
from operator import attrgetter
from weakref import WeakKeyDictionary

from pagermaid.common import _plugin_imports
from pyrogram import raw, types


class _ExpiringStatusType(type):
    def __instancecheck__(cls, status):
        return isinstance(status, raw.types.EmojiStatus) and status.until is not None


class EmojiStatusUntil(raw.types.EmojiStatus, metaclass=_ExpiringStatusType):
    """Construct and recognize current native statuses carrying an expiration."""

    __slots__ = ()

    def __new__(cls, *, document_id: int, until: int):
        if until is None:
            raise TypeError("EmojiStatusUntil requires an expiration timestamp")
        return raw.types.EmojiStatus(document_id=document_id, until=until)


class _PermanentStatusType(type):
    def __instancecheck__(cls, status):
        return isinstance(status, raw.types.EmojiStatus) and status.until is None


class EmojiStatus(raw.types.EmojiStatus, metaclass=_PermanentStatusType):
    """The permanent-only class name used inside a legacy plugin's own globals."""

    __slots__ = ()

    def __new__(cls, *, document_id: int):
        return raw.types.EmojiStatus(document_id=document_id)


# The loader retains module objects on hot reload, including names no longer assigned.
_adjusted_aliases = WeakKeyDictionary()


def _adjust_status_aliases(module, code):
    namespace = vars(module)
    previous = _adjusted_aliases.pop(module, ())
    markers = {name for name, value in namespace.items() if value is EmojiStatusUntil}
    if not previous and not markers:
        return

    # Wildcard imports can expose both classes incidentally. Require named bindings
    # in this generation as well as identity matches in the executed namespace.
    bound = {
        instruction.argval
        for instruction in get_instructions(code)
        if instruction.opname in {"STORE_NAME", "STORE_GLOBAL"}
    }
    for name in previous:
        if name not in bound and namespace.get(name) is EmojiStatus:
            namespace[name] = raw.types.EmojiStatus
    if markers.isdisjoint(bound):
        return
    aliases = {
        name for name, value in namespace.items() if value is raw.types.EmojiStatus
    }
    if aliases.isdisjoint(bound):
        return
    for name in aliases:
        namespace[name] = EmojiStatus
    _adjusted_aliases[module] = aliases


def _native_field(name):
    return property(attrgetter(name), lambda obj, value: setattr(obj, name, value))


class ChatEventFilter(types.ChatEventLogFilters):
    """Expose the historical keyword and attribute names over native filter state."""

    new_restrictions = _native_field("member_restrictions")
    new_privileges = _native_field("member_promotions")
    new_members = _native_field("member_joins")
    chat_info = _native_field("info_changes")
    chat_settings = _native_field("setting_changes")
    invite_links = _native_field("invite_link_changes")
    deleted_messages = _native_field("message_deletions")
    edited_messages = _native_field("message_edits")
    pinned_messages = _native_field("message_pins")
    leaving_members = _native_field("member_leaves")
    video_chats = _native_field("video_chat_changes")

    def __init__(
        self,
        *,
        new_restrictions: bool = False,
        new_privileges: bool = False,
        new_members: bool = False,
        chat_info: bool = False,
        chat_settings: bool = False,
        invite_links: bool = False,
        deleted_messages: bool = False,
        edited_messages: bool = False,
        pinned_messages: bool = False,
        leaving_members: bool = False,
        video_chats: bool = False,
    ):
        super().__init__()
        self.new_restrictions = new_restrictions
        self.new_privileges = new_privileges
        self.new_members = new_members
        self.chat_info = chat_info
        self.chat_settings = chat_settings
        self.invite_links = invite_links
        self.deleted_messages = deleted_messages
        self.edited_messages = edited_messages
        self.pinned_messages = pinned_messages
        self.leaving_members = leaving_members
        self.video_chats = video_chats


def install_legacy_types():
    if not hasattr(raw.types, "EmojiStatusUntil"):
        raw.types.EmojiStatusUntil = EmojiStatusUntil
    if not hasattr(types, "ChatEventFilter"):
        types.ChatEventFilter = ChatEventFilter
        if "ChatEventFilter" not in types.__all__:
            types.__all__.append("ChatEventFilter")
    if raw.types.EmojiStatusUntil is EmojiStatusUntil:
        _plugin_imports.after_plugin_import = _adjust_status_aliases
