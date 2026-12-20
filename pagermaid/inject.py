"""Compile callback signatures once and bind each call to the current SDK view."""

import inspect
from typing import Dict, Optional
from weakref import WeakKeyDictionary

from pagermaid import enums, services
from pagermaid._dispatch_backend import MESSAGE_PARAMETER_NAMES
from pagermaid_compat.kernel import bind_arguments

_plans = WeakKeyDictionary()


def _compile(function, message_names):
    parameters = inspect.signature(function).parameters
    return tuple(
        (
            name,
            getattr(p.annotation, "__name__", p.annotation),
            None if name in message_names else name.capitalize(),
        )
        for name, p in parameters.items()
    )


def bind_message(message, function, data, provider, message_names):
    try:
        if inspect.isfunction(function) and not hasattr(function, "__wrapped__"):
            key = (
                tuple(message_names),
                function.__code__,
                getattr(function, "__signature__", None),
                tuple(function.__annotations__.items()),
            )
            entry = _plans.get(function)
            if entry is None or entry[0] != key:
                entry = key, _compile(function, message_names)
                _plans[function] = entry
            plan = entry[1]
        else:
            plan = _compile(function, message_names)
    except Exception:
        # Legacy decorators use positional calling for non-introspectable callbacks.
        return None
    return bind_arguments(plan, message, provider.get, data)


def inject(message: enums.Message, function, **data) -> Optional[Dict]:
    return bind_message(message, function, data, services, MESSAGE_PARAMETER_NAMES)
