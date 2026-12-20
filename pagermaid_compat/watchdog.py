"""Process recovery for PagerMaid's authorized asyncio service.

Call arm() on the service loop after authorization and disarm() when shutdown
is requested. A zero timeout still permits an explicit SDK recovery. Importing
this module or waiting for an interactive login does not start a watchdog.
"""

import asyncio
import atexit
import hashlib
import json
import logging
import math
import os
import re
import stat
import sys
import threading
import time
from contextlib import ExitStack
from pathlib import Path

import _pagermaid_native as _native

_log = logging.getLogger(__name__)
# The native writer overwrites one fixed-size UTF-8 JSON line per restart.
_SLOT_SIZE = 384
_SLOTS = 16
_JOURNAL = "watchdog-restarts.jsonl"
_QUARANTINE_SECONDS = 15 * 60
_NAME = re.compile(r"[\w-]{1,64}\Z")
_DIGEST = re.compile(r"[a-f0-9]{64}\Z")
_SDK_REASONS = frozenset(
    {
        "sdk_stalled",
        "telegram_connect_incomplete",
        "telegram_dispatch_workers_stalled",
        "telegram_primary_state_inconsistent",
        "telegram_probe_cancellation_stalled",
        "telegram_reconnect_cancellation_stalled",
        "telegram_session_connect_stalled",
        "telegram_session_stop_stalled",
    }
)
_INTEGER_FIELDS = {
    "seq",
    "commit",
    "time",
    "timeout_ms",
    "stalled_ms",
    "backoff_seconds",
}
_RECORD_FIELDS = _INTEGER_FIELDS | {"reason", "plugin", "sha256"}
_session = None
_shutdown_pid = None
_shutdown_guard = None
# Registered by the external plugin loader before imports, including on reload.
_sources = {}
_ambiguous = set()

# -I -S prevents sitecustomize, .pth files or application imports before the
# predecessor has actually exited. The synchronization handle identifies that
# process object even if Windows reuses its PID. Only the fresh interpreter
# runs this gate. The frozen interpreter runs no Python during recovery.
_WINDOWS_GATE = """\
import _winapi, sys
handle = int(sys.argv.pop())
if _winapi.WaitForSingleObject(handle, _winapi.INFINITE) != _winapi.WAIT_OBJECT_0:
    raise SystemExit(75)
_winapi.CloseHandle(handle)
from subprocess import Popen, DEVNULL
from time import sleep
delay = 2
while True:
    try:
        Popen(sys.argv[1:], executable=sys.argv[1], stdin=sys.stdin or DEVNULL,
              stdout=sys.stdout or DEVNULL, stderr=sys.stderr or DEVNULL, close_fds=True)
        break
    except OSError:
        sleep(delay)
        delay = min(120, delay * 2)
"""


def _launch_argv():
    # Preserve the selected venv executable even when it is a POSIX symlink.
    python = os.path.abspath(sys.executable)
    original = sys.orig_argv[1:]
    tail = sys.argv[1:]
    pos = len(original) - len(tail) - 2
    if (
        pos >= 0
        and original[pos : pos + 2] == ["-m", "pagermaid"]
        and original[pos + 2 :] == tail
    ):
        return (python, *original)
    # Compatibility launchers can also import pagermaid.__main__.
    return (python, "-m", "pagermaid", *tail)


# Capture the command before plugin code can modify sys.argv or change CWD.
_ARGV = _launch_argv()


def _name(value):
    if isinstance(value, str):
        value = value.removeprefix("plugins.")
        if _NAME.fullmatch(value) and len(value.encode("utf-8")) <= 64:
            return value
    return ""


def _open_journal(root, create):
    directory = root / "data"
    if create:
        directory.mkdir(exist_ok=True)
    path = directory / _JOURNAL
    flags = os.O_RDWR | os.O_CREAT if create else os.O_RDONLY
    # Never follow a history-file link or hang on a pipe during service startup.
    if path.is_symlink():
        raise OSError("Unexpected watchdog history link")
    flags |= getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    flags |= getattr(os, "O_BINARY", 0)
    fd = os.open(path, flags, 0o600)
    try:
        info = os.fstat(fd)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_size > _SLOT_SIZE * _SLOTS
            or info.st_nlink > 1
        ):
            raise OSError("Invalid watchdog history file")
        return os.fdopen(fd, "r+b" if create else "rb", buffering=0)
    except BaseException:
        os.close(fd)
        raise


def _records(file):
    data = file.read(_SLOT_SIZE * _SLOTS)
    rows = []
    for index in range(0, len(data) - _SLOT_SIZE + 1, _SLOT_SIZE):
        slot = data[index : index + _SLOT_SIZE]
        try:
            row = json.loads(slot)
            if not isinstance(row, dict) or row.keys() != _RECORD_FIELDS:
                continue
            if any(
                type(row[k]) is not int or not 0 <= row[k] < 2**63
                for k in _INTEGER_FIELDS
            ):
                continue
            # The sequence at the end catches a torn overwrite of an older slot.
            if not row["seq"] or row.pop("commit") != row["seq"]:
                continue
            if (row["seq"] - 1) % _SLOTS != index // _SLOT_SIZE or row[
                "backoff_seconds"
            ] > 120:
                continue
            if (
                row["reason"] != "event_loop_stalled"
                and row["reason"] not in _SDK_REASONS
            ):
                continue
            if not isinstance(row["plugin"], str) or row["plugin"] != _name(
                row["plugin"]
            ):
                continue
            if not isinstance(row["sha256"], str) or (
                row["sha256"] and not _DIGEST.fullmatch(row["sha256"])
            ):
                continue
            rows.append(row)
        except (ValueError, TypeError, UnicodeError, RecursionError):
            continue
    return sorted(rows, key=lambda row: row["seq"])


def restart_history(workdir=None):
    """Return up to 16 validated restart records, oldest first, without creating state."""
    root = (
        Path(workdir)
        if workdir is not None
        else (_session.root if _session else Path.cwd())
    )
    try:
        with _open_journal(root, False) as file:
            return _records(file)
    except OSError:
        # An inaccessible journal cannot authorize quarantining a plugin.
        # Arming reports the write failure and still enables bounded recovery.
        return []


def blocked_plugin(name: str, path: Path) -> bool:
    """Check external plugins/<name>.py before import and register its identity.

    Skip an identical file for 15 minutes after a hard stall in that plugin's
    executing callback. Editing the source releases it on the next scan. Built-in
    modules, links, unknown identities and explicit SDK restarts cannot quarantine.
    """
    if not name or name != _name(name):
        return False
    source = Path(path).absolute()
    if source.parent.name != "plugins" or source.name != name + ".py":
        return False
    try:
        root = source.parent.parent.resolve()
        if source.resolve() != root / "plugins" / source.name or not source.is_file():
            return False
        digest = hashlib.sha256()
        with source.open("rb") as file:
            for block in iter(lambda: file.read(65536), b""):
                digest.update(block)
    except (OSError, RuntimeError):
        return False
    fingerprint = digest.hexdigest()
    key = (root, name)
    now = time.time()
    for row in reversed(restart_history(root)):
        if (
            row["reason"] == "event_loop_stalled"
            and row["plugin"] == name
            and row["sha256"] == fingerprint
            and 0 <= now - row["time"] < _QUARANTINE_SECONDS
        ):
            remaining = math.ceil(row["time"] + _QUARANTINE_SECONDS - now)
            _log.warning(
                "Skipping external plugin %s after its callback stalled the event loop. "
                "Reload after %d seconds or edit its source and reload.",
                name,
                remaining,
            )
            return True
    previous = _sources.get(key)
    if previous and previous != fingerprint:
        # An old suspended callback can outlive a hot reload. With only a name
        # as its marker neither revision can be blamed until a fresh process.
        _ambiguous.add(key)
    _sources[key] = fingerprint
    return False


class _Session:
    def __init__(self, root, timeout_ms):
        self.root = root
        self.source_root = root.resolve()
        self.pid = os.getpid()
        self.thread = threading.get_ident()
        self.timer = self.native = self.last_restart = None
        self.interval = min(1.0, timeout_ms / 4000)
        self.last_pulse = None
        self.plugin = ""

    def enable_native(self, timeout_ms):
        with ExitStack() as stack:
            rows = []
            try:
                file = stack.enter_context(_open_journal(self.root, True))
                rows = _records(file)
                slot = rows[-1]["seq"] % _SLOTS if rows else 0
                file.seek(slot * _SLOT_SIZE)
            except OSError:
                file = None
                _log.error(
                    "Watchdog restart history is unavailable. Recovery will wait "
                    "at least 30 seconds per handover."
                )
            self.last_restart = rows[-1] if rows else None
            previous = self.last_restart or {}
            seq = previous.get("seq", 0) + 1
            handle = file.fileno() if file is not None else None
            if os.name == "nt":
                import msvcrt
                from subprocess import list2cmdline

                # A venv redirector can drop the extra synchronization handle.
                # The gated app always uses the original, selected executable.
                executable = os.path.abspath(sys._base_executable or sys.executable)
                command = list2cmdline(
                    [executable, "-I", "-S", "-c", _WINDOWS_GATE, *_ARGV]
                )
                if handle is not None:
                    handle = msvcrt.get_osfhandle(handle)
            else:
                executable = _ARGV[0]
                command = (
                    tuple(map(os.fsencode, _ARGV)),
                    tuple(key + b"=" + value for key, value in os.environb.items()),
                )
            native = _native.watchdog_arm(
                timeout_ms,
                os.fspath(self.root),
                executable,
                command,
                handle,
                seq,
                previous.get("time", 0),
                previous.get("backoff_seconds", 0),
            )
            if _session is self:
                self.native = native
            else:
                _native.watchdog_disarm(native)

    def tick(self, loop):
        if _session is self and self.pid == os.getpid():
            pulse()
            self.timer = loop.call_later(self.interval, self.tick, loop)


def _milliseconds(timeout):
    timeout = float(timeout)
    if not math.isfinite(timeout) or timeout < 0 or timeout > 9_223_372_036:
        raise ValueError("Invalid watchdog timeout")
    return math.ceil(timeout * 1000)


def arm(timeout: float, workdir: Path):
    """Enable native recovery on this running service loop. Zero disables the heartbeat."""
    global _session
    timeout_ms = _milliseconds(timeout)
    if _shutdown_pid == os.getpid():
        return
    loop = asyncio.get_running_loop() if timeout_ms else None
    disarm()
    session = _Session(Path(workdir).absolute(), timeout_ms)
    _session = session
    atexit.register(disarm)
    if timeout_ms:
        try:
            session.enable_native(timeout_ms)
            session.tick(loop)
        except BaseException:
            if _session is session:
                disarm()
            raise
    else:
        rows = restart_history(session.root)
        session.last_restart = rows[-1] if rows else None


async def start(timeout=60, *, cwd=None):
    """Async lifecycle entry point for callers that await startup."""
    arm(timeout, Path.cwd() if cwd is None else cwd)


def pulse():
    """Record progress from the service loop. Executor threads cannot feed the watchdog."""
    session = _session
    if (
        session is not None
        and session.native is not None
        and session.interval
        and session.pid == os.getpid()
        and session.thread == threading.get_ident()
    ):
        _native.watchdog_pulse(session.native)
        session.last_pulse = time.monotonic()


def set_active_plugin(name: str):
    """Mark a registered external plugin slice on the service loop. An empty name clears it."""
    session = _session
    if (
        session is None
        or session.native is None
        or not session.interval
        or session.pid != os.getpid()
        or session.thread != threading.get_ident()
    ):
        return
    name = _name(name)
    key = (session.source_root, name)
    fingerprint = _sources.get(key)
    if fingerprint is None:
        name = ""
    _native.watchdog_label(
        session.native, name, "" if key in _ambiguous else fingerprint or ""
    )
    session.plugin = name


def restart(reason: str):
    """Request handover for a confirmed SDK stall, including after arm(0, workdir).

    Must be called on the service thread. Late requests after disarm return False.
    Known SDK diagnostic codes are retained. Other descriptions map to sdk_stalled.
    """
    if _shutdown_pid == os.getpid():
        return False
    session = _session
    if (
        session is None
        or session.pid != os.getpid()
        or session.thread != threading.get_ident()
    ):
        return False
    if session.native is None:
        session.enable_native(0)
    if _session is not session:
        return False
    code = reason if type(reason) is str and reason in _SDK_REASONS else "sdk_stalled"
    _native.watchdog_restart(session.native, code)
    return True


def snapshot():
    """Report the last monotonic loop pulse, executing external plugin and last restart."""
    session = _session
    if session is None or session.pid != os.getpid():
        session = None
    last = session.last_pulse if session else None
    return {
        "armed": last is not None,
        "last_progress": last,
        "age_seconds": time.monotonic() - last if last is not None else None,
        "plugin": session.plugin if session else "",
        "last_restart": dict(session.last_restart)
        if session and session.last_restart
        else None,
    }


last_progress = snapshot


def disarm():
    """Cancel the timer, revoke SDK escalation and join the native thread before shutdown."""
    global _session
    session, _session = _session, None
    if session is not None:
        atexit.unregister(disarm)
        if session.pid == os.getpid():
            if session.timer is not None:
                session.timer.cancel()
            if session.native is not None:
                _native.watchdog_disarm(session.native)


def begin_shutdown(timeout: float):
    """Revoke recovery and bound this standalone process's remaining lifetime.

    A positive value is the exact monotonic deadline in seconds, with no added
    grace. Repeated positive requests keep the first deadline. Zero disables
    forced exit. Call only for the application's deliberate stop, before cleanup.
    """
    global _shutdown_pid, _shutdown_guard
    timeout_ms = _milliseconds(timeout)
    pid = os.getpid()
    if _shutdown_pid == pid:
        if not timeout_ms and _shutdown_guard is not None:
            guard, _shutdown_guard = _shutdown_guard, None
            # Cancelling forced exit keeps recovery revoked for this shutdown.
            _native.watchdog_disarm(guard)
        return
    _shutdown_pid, _shutdown_guard = pid, None
    try:
        session = _session
        recovery = (
            session.native if session is not None and session.pid == pid else None
        )
        _shutdown_guard = _native.watchdog_begin_shutdown(timeout_ms, recovery)
    finally:
        # disarm() cannot cancel the independent terminal deadline. A late SDK
        # escalation or a startup task finishing during shutdown cannot relaunch.
        disarm()


def finish_shutdown():
    """Cancel the exit deadline after the outer runner and its cleanup have returned."""
    global _shutdown_pid, _shutdown_guard
    pid, guard = _shutdown_pid, _shutdown_guard
    if pid == os.getpid():
        _native.watchdog_finish_shutdown(guard)
    _shutdown_pid = _shutdown_guard = None
