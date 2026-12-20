import datetime
import functools
import inspect
from collections import OrderedDict
from time import monotonic
from typing import Any

from pydantic import BaseModel


class Cache(BaseModel):
    value: Any
    time: datetime.datetime | None


def cache(ttl=datetime.timedelta(minutes=15)):
    """Cache async results per bound argument, including parameter defaults."""

    def wrap(func):
        signature = inspect.signature(func)
        entries = OrderedDict()
        seconds = ttl.total_seconds() if hasattr(ttl, "total_seconds") else float(ttl)

        @functools.wraps(func)
        async def wrapped(*args, **kw):
            arguments = signature.bind(*args, **kw)
            arguments.apply_defaults()
            # Keep support for unhashable SDK objects and separate argument boundaries.
            key = tuple(
                (name, str(value)) for name, value in arguments.arguments.items()
            )
            now = monotonic()
            while entries and next(iter(entries.values()))[0] < now:
                entries.popitem(last=False)
            if key in entries:
                return entries[key][1]

            value = await func(*args, **kw)
            if seconds >= 0:
                # Insert in expiry order even if two calls for the same key
                # completed concurrently. Expired one-off calls cannot pile up.
                entries.pop(key, None)
                entries[key] = (monotonic() + seconds, value)
                if len(entries) > 4096:
                    entries.popitem(last=False)
            return value

        return wrapped

    return wrap
