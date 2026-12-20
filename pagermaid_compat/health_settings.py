"""Liveness defaults shared by normal launches and migrated v1.5 configurations."""

from math import isfinite

DEFAULTS = {
    "watchdog_timeout": 60.0,
    "shutdown_timeout": 30.0,
    "callback_timeout": 120.0,
    "command_timeout": 3600.0,
    "probe_interval": 60.0,
    "probe_timeout": 15.0,
    "probe_failures": 3,
}


def parse_health(value):
    if value is None:
        value = {}
    if not isinstance(value, dict):
        raise ValueError("health must be a YAML mapping")
    result = dict(DEFAULTS, **value)
    for name in DEFAULTS:
        raw = result[name]
        try:
            number = float(raw)
        except (TypeError, ValueError, OverflowError):
            raise ValueError(f"Invalid health.{name}") from None
        if isinstance(raw, bool) or not isfinite(number) or number < 0:
            raise ValueError(f"Invalid health.{name}")
        if name == "probe_failures":
            if number < 1 or not number.is_integer():
                raise ValueError("health.probe_failures must be a positive integer")
            result[name] = int(number)
        elif name == "probe_timeout" and number <= 0:
            raise ValueError("health.probe_timeout must be positive")
        else:
            result[name] = number
    return result
