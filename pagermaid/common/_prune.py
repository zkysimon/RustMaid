"""Range selection, batching and reports for the native prune commands."""

from asyncio import sleep
from contextlib import suppress

from pagermaid.utils import lang
from pagermaid.utils.bot_utils import log


def message_count(argument):
    count = int(argument)
    if count < 0:
        raise ValueError("Expected a non-negative message count")
    return count


async def delete_batches(client, chat, identifiers, limit=None):
    # Pyrogram's thread and search iterators page by position. Deleting a
    # page before fetching the next one would shift the remaining positions.
    selected = []
    if limit != 0:
        async for message_id in identifiers:
            selected.append(message_id)
            if len(selected) == limit:
                break
    for start in range(0, len(selected), 100):
        await client.delete_messages(chat, selected[start : start + 100])
    return len(selected)


async def finish_prune(notify, removed, requested, hint=None):
    async def notification():
        result = await notify(removed, requested)
        await sleep(1)
        await result.delete()

    if hint is None:
        await log(f"{lang('prune_hint1')} {removed} {lang('prune_hint2')}")
        await notification()
    else:
        await log(
            f"{lang('prune_hint1')}{lang(hint)} {removed} / {requested} {lang('prune_hint2')}"
        )
        with suppress(ValueError):
            await notification()
