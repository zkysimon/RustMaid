"""Identify the plugin currently *executing* on the event loop, not one waiting for I/O."""

import inspect
import threading
from contextlib import contextmanager
from types import coroutine

_marker = None
_thread = None
_current = ""


def configure(marker=None):
    global _marker, _thread, _current
    _marker = marker
    _thread = threading.get_ident() if marker is not None else None
    _current = ""


@contextmanager
def plugin_section(owner):
    global _current
    if (
        _marker is None
        or not owner
        or threading.get_ident() != _thread
        or owner == _current
    ):
        yield
        return
    previous = _current
    _marker(owner)
    _current = owner
    try:
        yield
    finally:
        _current = previous
        if _marker is not None:
            _marker(previous)


@coroutine
def _drive(owner, iterator):
    # Forward the complete await protocol, including cancellation. Releasing
    # the label at each yield prevents accidental quarantine of a sleeping hook.
    try:
        with plugin_section(owner):
            pending = next(iterator)
        while True:
            try:
                incoming = yield pending
            except GeneratorExit:
                close = getattr(iterator, "close", None)
                if close is not None:
                    with plugin_section(owner):
                        close()
                raise
            except BaseException as exc:
                throw = getattr(iterator, "throw", None)
                if throw is None:
                    raise
                with plugin_section(owner):
                    pending = throw(exc)
            else:
                with plugin_section(owner):
                    pending = (
                        next(iterator) if incoming is None else iterator.send(incoming)
                    )
    except StopIteration as done:
        return done.value


async def run_owned(owner, make_awaitable):
    if _marker is None or not owner or threading.get_ident() != _thread:
        result = make_awaitable()
        return await result if inspect.isawaitable(result) else result
    with plugin_section(owner):
        result = make_awaitable()
        if not inspect.isawaitable(result):
            return result
        iterator = result.__await__() if hasattr(result, "__await__") else result
    return await _drive(owner, iterator)
