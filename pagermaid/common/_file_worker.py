"""Blocking operations that must finish before their caller releases a file or lock."""

import asyncio


async def finish_file_operation(function, *args):
    work = asyncio.create_task(asyncio.to_thread(function, *args))
    cancelled = False
    while not work.done():
        try:
            await asyncio.shield(work)
        except asyncio.CancelledError:
            # The OS thread continues. Keep the archive path and writer lock alive
            # until the atomic file transaction has completed or rolled back.
            cancelled = True
    result = work.result()
    if cancelled:
        raise asyncio.CancelledError
    return result
