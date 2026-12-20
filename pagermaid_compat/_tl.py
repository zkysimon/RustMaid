"""Translate generated TL payloads between the two pinned SDKs (layer 233)."""

from datetime import datetime, timedelta, timezone
from functools import lru_cache
from inspect import signature
from typing import get_args

from pyrogram.raw import core
from pyrogram.raw.all import objects as pyro_objects
from telethon.extensions import BinaryReader
from telethon.tl import TLObject, TLRequest
from telethon.tl.alltlobjects import tlobjects

_EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)


@lru_cache(maxsize=None)
def _fields(constructor):
    """Match generated fields by constructor ID; the SDKs escape TL `from` differently."""
    pyro = pyro_objects[constructor]
    tele = tlobjects[constructor]
    p_params = signature(pyro).parameters
    t_params = signature(tele).parameters
    fields = []
    for name in pyro.__slots__:
        t_name = "from_" if name == "from_peer" and name not in t_params else name
        param = p_params[name]
        vector = str(param.annotation).startswith("list[")
        fields.append((
            name, t_name, datetime in get_args(t_params[t_name].annotation),
            vector and param.default is None,
            vector and str(param.annotation).startswith("list[raw."),
        ))
    return fields


class _PresentVector(core.List):
    # Kurigram's writer tests truthiness for the flag, but writes every non-None vector.
    def __bool__(self):
        return True


class _TimestampReader(BinaryReader):
    # Pyrogram TL constructors take integer dates, including epoch zero.
    tgread_date = BinaryReader.read_int


def _pyro_fields(obj, for_parse):
    if isinstance(obj, list):
        return [_pyro_fields(item, for_parse) for item in obj]
    if not isinstance(obj, TLObject):
        return obj
    fields = {}
    for name, t_name, _, optional_vector, _ in _fields(obj.CONSTRUCTOR_ID):
        value = getattr(obj, t_name)
        if optional_vector and value is None and for_parse:
            # Pyrogram's high-level parsers iterate over absent vector fields.
            fields[name] = []
        elif optional_vector and value == []:
            fields[name] = core.List() if for_parse else _PresentVector()
        else:
            fields[name] = _pyro_fields(value, for_parse)
    return pyro_objects[obj.CONSTRUCTOR_ID](**fields)


def to_pyrogram(obj, *, for_parse=False):
    """Convert a resolved Telethon TL object to a generated Pyrogram object.

    `for_parse` reproduces the defaults expected by Pyrogram high-level update parsers.
    """
    if isinstance(obj, (list, tuple)):
        return [to_pyrogram(item, for_parse=for_parse) for item in obj]
    if not isinstance(obj, TLObject):
        return obj
    # Use Telethon's typed reader for nested vectors. Pyrogram's untyped vector
    # reader can mistake a vector of short constructors for bare ints or longs.
    with _TimestampReader(bytes(obj)) as reader:
        return _pyro_fields(reader.tgread_object(), for_parse)


def _boxed_items(items):
    # Kurigram may already have decoded four- or eight-byte boxed objects as
    # integers. Recover them with the native reader only in schema-declared
    # object vectors; genuine vectors of integers must stay integers.
    if items and isinstance(items[0], int):
        from struct import error as StructError
        from telethon.errors import TypeNotFoundError

        for primitive in (core.Int, core.Long):
            try:
                wire = b"".join(primitive(item) for item in items)
                with BinaryReader(wire) as reader:
                    result = [reader.tgread_object() for _ in items]
                    if reader.tell_position() == len(wire):
                        return result
            except (OverflowError, StructError, BufferError, TypeNotFoundError):
                continue
        raise ValueError("Invalid boxed TL vector from Pyrogram")
    return [to_telethon(item) for item in items]


def to_telethon(obj):
    """Convert Pyrogram raw objects, vectors and primitive results to native Telethon."""
    if isinstance(obj, (list, tuple)):
        return [to_telethon(item) for item in obj]
    if not isinstance(obj, core.TLObject):
        return obj
    fields = {}
    for name, t_name, date, optional_vector, boxed_vector in _fields(obj.ID):
        value = getattr(obj, name)
        # Pyrogram's reader returns a plain [] for a missing optional vector
        # and core.List for a present one. Reserializing both with .write()
        # emits spurious bytes and shifts every field that follows.
        if optional_vector and type(value) is list and not value:
            value = None
        if value is not None and date:
            value = _EPOCH + timedelta(seconds=value)
        elif value is not None and boxed_vector:
            value = _boxed_items(value)
        else:
            value = to_telethon(value)
        fields[t_name] = value
    return tlobjects[obj.ID](**fields)


def rpc_result(request, obj):
    """Use the result type of the request to distinguish bare and boxed vectors."""
    if isinstance(obj, list) and obj:
        while isinstance(getattr(request, "query", None), TLRequest):
            request = request.query
        if request.read_result is TLRequest.read_result:
            if type(obj[0]) is int:
                return _boxed_items(obj)
        else:
            # These generated readers are for Vector<int> and Vector<long>.
            # Pyrogram interprets two valid int32 values as Bool constructors.
            return [
                int.from_bytes(core.Bool(item), "little", signed=True)
                if isinstance(item, bool) else item for item in obj
            ]
    return to_telethon(obj)
