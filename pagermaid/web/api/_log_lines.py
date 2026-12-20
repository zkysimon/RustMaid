"""Snapshot just the requested log tail, without pinning the live log during HTTP I/O."""

import io
import re
import sys
from contextlib import ExitStack
from itertools import islice
from tempfile import TemporaryFile

_LINE_BREAK = re.compile(rb"\r\n?|\n")


def _start_of_tail(stream, end, count):
    position = end
    remaining = count
    while position:
        start = max(0, position - 64 * 1024)
        stream.seek(start)
        block = stream.read(position - start)
        if start and block.startswith(b"\n"):
            stream.seek(start - 1)
            if stream.read(1) == b"\r":
                start -= 1
                block = b"\r" + block
        breaks = [match.end() for match in _LINE_BREAK.finditer(block)]
        if position == end and breaks and breaks[-1] == len(block):
            breaks.pop()  # A final terminator belongs to the last actual line.
        if len(breaks) >= remaining:
            return start + breaks[-remaining]
        remaining -= len(breaks)
        position = start
    return 0


def log_lines(path, count):
    with ExitStack() as resources:
        with open(path, "rb") as live:
            end = live.seek(0, io.SEEK_END)
            start = _start_of_tail(live, end, count) if count > 0 else 0
            live.seek(start)
            remaining = end - start
            # On CPython 3.10 SpooledTemporaryFile lacks the BufferedIOBase
            # interface required by TextIOWrapper. Both of these implement it.
            snapshot = resources.enter_context(io.BytesIO() if remaining <= 128 * 1024 else TemporaryFile())
            while remaining:
                block = live.read(min(remaining, 64 * 1024))
                if not block:
                    break
                snapshot.write(block)
                remaining -= len(block)
        snapshot.seek(0)
        with io.TextIOWrapper(snapshot, encoding="utf-8") as lines:
            if count >= 0:
                yield from lines
            else:
                yield from islice(lines, min(-count, sys.maxsize), None)
