"""Await SDK objects on the worker's own event loop. Rust supplies the operations."""
import asyncio
from contextlib import nullcontext
from functools import wraps
from telethon.helpers import _maybe_await as resolve


def function_adapter(function):
    @wraps(function)
    def call(*args, **kwargs):
        return function(*args, **kwargs)
    return call


def method_adapter(function):
    @wraps(function)
    def call(self, *args, **kwargs):
        return function(self, *args, **kwargs)
    return call


async def pyro_command_handler(self, client: "Client", message: "Message"):
    await self._invoke(message, client)


async def modify_command_handler(self, context: "Message"):
    await self._invoke(context)


async def paste_pb(content: str, private: bool = True, sunset: int = 3600):
    response = await _post_paste(content, private, sunset)
    return None if response.is_error else response.headers.get("location")


async def reacted_filter(_, __, m):
    return m.reactions is not None


async def collect(iterator):
    return [entry async for entry in iterator]


async def scoped_dependency(check, *args, **kwargs):
    with check(*args, **kwargs):
        yield


def coroutine(function):
    @wraps(function)
    async def call(*args, **kwargs):
        return await resolve(function(*args, **kwargs))
    return call


async def then(value, success=None, failure=None, cleanup=None, *, context=nullcontext(), exceptions=Exception):
    async with context:
        try:
            value = await resolve(value)
            return await resolve(success(value)) if success is not None else value
        except exceptions as exc:
            if failure is None:
                raise
            return failure(exc)
        finally:
            if cleanup is not None:
                await resolve(cleanup())


async def delete_message(message):
    try:
        await message.delete()
        return True
    except Exception:
        return False


async def delayed_delete(message, delay):
    await asyncio.sleep(delay)
    return await message.delete()


async def run_hooks(calls):
    async def invoke(function, args, kwargs):
        return await resolve(function(*args, **kwargs))
    return await asyncio.gather(*(invoke(*call) for call in calls), return_exceptions=True)


async def prune_messages(client, chat, history, accept, count):
    identifiers = []
    if count:
        async for message in history:
            if accept(message):
                identifiers.append(message.id)
                if len(identifiers) == count:
                    break
    for start in range(0, len(identifiers), 100):
        await client.delete_messages(chat, identifiers[start:start + 100])
    return len(identifiers)
