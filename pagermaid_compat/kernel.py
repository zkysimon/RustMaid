"""In-process C++ core used by the application and both plugin bindings."""

try:
    import _pagermaid_native as _core
    from _pagermaid_native import (
        Router,
        accepts_sudo,
        bind_arguments,
        claim,
        new_namespaces,
        scan_plugins,
        split_arguments,
    )
except ModuleNotFoundError as error:
    if error.name != "_pagermaid_native":
        raise
    raise ImportError(
        "PagerMaid's native core is missing. Build it with this interpreter: "
        "python build.py --native-only"
    ) from error

# Detect an old, already-compiled library before Telegram login. Otherwise a
# source upgrade can appear to work until shutdown or its first recovery.
_required_watchdog = (
    "watchdog_arm", "watchdog_disarm", "watchdog_pulse", "watchdog_label",
    "watchdog_restart", "watchdog_begin_shutdown", "watchdog_finish_shutdown",
)
if any(not callable(getattr(_core, name, None)) for name in _required_watchdog):
    raise ImportError("Rebuild the native core for this version of PagerMaid: python build.py --native-only")


__all__ = [
    "Router",
    "accepts_sudo",
    "bind_arguments",
    "claim",
    "new_namespaces",
    "scan_plugins",
    "split_arguments",
]
