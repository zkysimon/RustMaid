"""Live command prefixes shared by the two SDKs and the native candidate index."""

import asyncio
import logging
import pickle
import re
import sys
import unicodedata
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from threading import RLock

DEFAULTS = ("-", ",", "，")
_OWNER_HINT = ",，-"
_KEY = "pagermaid.command_prefixes"
_QUALIFIER = re.compile(r"(pyro|modify):", re.IGNORECASE)
_log = logging.getLogger(__name__)
_BLANK_GLYPHS = (
    "\u115f\u1160\u2800\u3164\uffa0"  # Hangul fillers and the blank braille pattern
)


def _visible(ch):
    category = unicodedata.category(ch)
    return ch not in _BLANK_GLYPHS and (category[0] in "LNPS" or category == "Co")


def _values(values):
    if isinstance(values, str):
        values = (values,)
    try:
        values = tuple(values)
    except TypeError:
        raise ValueError("Expected a sequence of command prefixes") from None
    ordered = {}
    for item in values:
        if not isinstance(item, str) or not str.__len__(item):
            raise ValueError("Each command prefix must be a nonempty string")
        # Store plain immutable strings, including when the caller supplies
        # Pyrogram's text subclass with its SDK-specific indexing.
        value = str.__str__(item)
        if value.startswith("/"):
            raise ValueError(
                "Prefixes starting with / are reserved for authenticated sudo commands"
            )
        if any(
            ch.isspace()
            or (ch != "\u200d" and unicodedata.category(ch) in {"Cc", "Cf", "Cs"})
            for ch in value
        ):
            raise ValueError(
                "Command prefixes cannot contain whitespace or control characters"
            )
        # An internal ZWJ is meaningful in emoji and scripts. A joiner,
        # variation selector or other combining mark by itself is invisible.
        if not all(any(map(_visible, part)) for part in value.split("\u200d")):
            raise ValueError(
                "Each command prefix or joined component needs a visible character"
            )
        ordered[value] = None
    return tuple(ordered)


@dataclass(frozen=True, slots=True, eq=False)
class _Settings:
    values: tuple[str, ...]
    expression: str
    leading: re.Pattern

    @classmethod
    def make(cls, values):
        if not values:
            raise ValueError("At least one command prefix is required")
        expression = "|".join(
            re.escape(v) for v in sorted(values, key=len, reverse=True)
        )
        return cls(values, expression, re.compile(expression))

    def prefix(self, text):
        if not text:
            return ""
        if self is _DEFAULT:
            first = str.__getitem__(text, 0)
            return first if first in _OWNER_HINT else ""
        match = self.leading.match(text)
        return match[0] if match else ""

    def preferred(self, dialect):
        candidates = ("-",) if dialect == "modify" else (",", "，")
        return next((v for v in candidates if v in self.values), self.values[0])


_DEFAULT = _Settings.make(DEFAULTS)
# A module reload reuses the canonical open store. Importing this module in a
# standalone SDK dispatcher must never initialize PagerMaid or a Telegram client.
_store = getattr(sys.modules.get("pagermaid.dependence._sqlite"), "sqlite", None)
_live = _DEFAULT if _store is None else None
_needs_repair = False
_writers = RLock()
_packet = ContextVar("pagermaid_packet_prefixes", default=None)


def initialize(store):
    """Bind the application's existing autocommit SqliteDict. Reading stays lazy."""
    global _store, _live, _needs_repair
    with _writers:
        if _store is not store:
            _store = store
            _live = None
            _needs_repair = False


def _latest():
    global _live, _needs_repair
    state = _live
    if state is not None:
        return state
    with _writers:
        if _live is None:
            try:
                saved = _store.get(_KEY, DEFAULTS)
                if not isinstance(saved, (list, tuple)):
                    raise TypeError("stored prefixes must be a list or tuple")
                values = _values(saved)
                _live = _DEFAULT if values == DEFAULTS else _Settings.make(values)
            except (
                ValueError,
                TypeError,
                EOFError,
                pickle.UnpicklingError,
                ImportError,
                AttributeError,
            ) as exc:
                _needs_repair = True
                _live = _DEFAULT
                _log.warning(
                    "Invalid stored %s (%s). Using the default prefixes. "
                    "Use the prefix reset command to repair the stored value.",
                    _KEY,
                    exc,
                )
        return _live


def current() -> tuple[str, ...]:
    return _latest().values


def preferred(dialect="pyro") -> str:
    return _latest().preferred(dialect)


@contextmanager
def packet_scope():
    """Pin candidate selection, SDK matches and arbitration to one generation."""
    token = _packet.set(_latest())
    try:
        yield
    finally:
        _packet.reset(token)


def _active():
    return _packet.get() or _latest()


def matched_prefix(text):
    """Return the actual, longest configured owner prefix on this message."""
    return _active().prefix(text)


def _qualifier(text, pos):
    # Pyrogram's Str.__getitem__ uses Telegram's UTF-16 offsets. The regex
    # engine, str.startswith and str.removeprefix all use Unicode code points.
    if not str.startswith(text, ("p", "P", "m", "M"), pos):
        return None
    return _QUALIFIER.match(text, pos)


def routing_text(text: str) -> str:
    """Build the native routing/health key. SDK callbacks receive the original."""
    if not text or text.startswith("/"):
        return text
    prefix = matched_prefix(text)
    if not prefix:
        # A disabled historical prefix cannot admit a command. Unfiltered raw
        # subscriptions still receive the actual text through their SDK.
        return "" if str.startswith(text, DEFAULTS) else text
    end = len(prefix)
    qualifier = _qualifier(text, end)
    if qualifier:
        marker = "-" if qualifier[1][0].lower() == "m" else ","
        return marker + str.removeprefix(text, prefix + qualifier[0])
    if prefix in DEFAULTS:
        return text
    return "," + str.removeprefix(text, prefix)


def ownership_key(text):
    """Translate a matched command for the native namespace arbitration gate."""
    if text.startswith("/"):
        qualifier = _qualifier(text, 1)
        return "/" + qualifier[0] if qualifier else "/"
    prefix = matched_prefix(text)
    if not prefix:
        return None
    qualifier = _qualifier(text, len(prefix))
    if qualifier:
        return "/modify:" if qualifier[1][0].lower() == "m" else "/pyro:"
    # Historical prefixes choose their original owner on collisions. A custom
    # unqualified prefix, like bare sudo, needs a unique owner.
    return prefix if prefix in DEFAULTS else "/"


class OwnerPattern:
    """One command's regex over the unmodified SDK message, cached by settings."""

    def __init__(self, command, scope):
        self.command = command
        self.scope = scope
        self._cached = None
        self.compiled()  # Report invalid plugin patterns during registration.

    def compiled(self):
        state = _active()
        cached = self._cached
        if cached is None or cached[0] is not state:
            # A successful lookahead is atomic even on Python 3.10. Capturing
            # the longest literal prefix there prevents a shorter alternative
            # from taking over when the command itself fails to match.
            prefix = rf"(?=(?-i:({state.expression})))\1"
            qualifier = r"(?!pyro:|modify:)"
            if self.scope in ("pyro", "modify"):
                qualifier = rf"(?:{self.scope}:|{qualifier})"
            pattern = re.compile(
                rf"^{prefix}{qualifier}(?:{self.command})(?: |$)([\s\S]*)",
                re.IGNORECASE,
            )
            cached = self._cached = (state, pattern)
        return cached[1]

    def match(self, text):
        return self.compiled().match(text)


def _change(action, values):
    global _live, _needs_repair
    with _writers:
        state = _latest()
        old = state.values
        if action == "reset":
            new = DEFAULTS
        elif action == "set":
            new = values
        elif action == "add":
            new = tuple(dict.fromkeys((*old, *values)))
        else:
            if any(v not in old for v in values):
                raise ValueError("remove needs currently configured command prefixes")
            new = tuple(v for v in old if v not in values)
        if new != old:
            state = _DEFAULT if new == DEFAULTS else _Settings.make(new)
        elif action != "reset" and not (action == "set" and _needs_repair):
            return old
        # Explicit set/reset also repairs an invalid stored value when the
        # effective defaults already match. The shared autocommit SqliteDict's
        # single REPLACE waits for commit before __setitem__ returns.
        _store[_KEY] = new
        _needs_repair = False
        _live = state
    # Help registration has its own lock and can read the latest settings.
    # Refresh outside the storage lock so those locks never nest in reverse.
    dispatch = sys.modules.get("pagermaid._dispatch")
    refresh = getattr(dispatch, "refresh_prefix_help", None)
    if refresh is not None:
        refresh()
    return new


async def update(action, values=()) -> tuple[str, ...]:
    """Commit a validated change in the shared store and publish one snapshot."""
    if action not in ("set", "add", "remove", "reset"):
        raise ValueError("Expected set, add, remove or reset")
    values = _values(values)
    if action == "reset" and values:
        raise ValueError("reset takes no command prefixes")
    if action != "reset" and not values:
        raise ValueError(f"{action} needs at least one command prefix")
    if _store is None:
        from pagermaid.dependence._sqlite import sqlite

        initialize(sqlite)
    # The worker owns persistence and publication together, including when an
    # awaiting command is cancelled during SQLite I/O. Readers keep the old
    # immutable generation throughout the write.
    return await asyncio.to_thread(_change, action, values)
