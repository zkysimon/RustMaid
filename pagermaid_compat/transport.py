"""A native Telethon API and event view over the application's Pyrogram client.

Pyrogram owns the connection, authorization, data-center sessions and update
loop. The Telethon MemorySession holds only entity/file metadata.
"""

import asyncio
from collections.abc import Mapping
from threading import Lock

from pyrogram import errors as pyro_errors, raw
from pyrogram.types import Message as PyroMessage
from telethon import TelegramClient, errors, events, functions, types, utils
from telethon.client.updates import EventBuilderDict
from telethon.sessions import MemorySession
from telethon.tl import TLRequest

from ._lifecycle import ManagedLifecycle
from ._media import CdnDownload, close_cdn, managed_file_iterator
from ._tl import rpc_result, to_pyrogram, to_telethon
from ._peer_cache import initialize_caches

__all__ = ["get_client", "prepare_events", "convert_hook_message", "to_pyrogram", "to_telethon"]

_client_lock = Lock()


def _rpc_error(exc, request):
    # Kurigram retains the exact wire error, including negative codes and
    # parameters. SDK helpers can also raise a locally constructed error.
    raw = exc.raw
    if raw is None:
        name = exc.ID or exc.NAME or type(exc).__name__
        if exc.value is not None:
            name = name.replace("_X", "_" + str(exc.value))
        raw = types.RpcError(exc.CODE or 400, name)
    return errors.rpc_message_to_error(raw, request)


class _Sender:
    """Endpoint used by native Telethon methods (including DC-specific stats)."""

    def __init__(self, client, endpoint):
        self.client = client
        self.endpoint = endpoint

    async def send(self, request, ordered=False):
        return await self.client._call(self, request, ordered=ordered)


class _Client(ManagedLifecycle, TelegramClient):
    def __init__(self, primary):
        self._primary = primary
        self._init_lifecycle()
        self._me_source = self._me = None
        self._needs_full_user = False
        # A session-string-only primary need not expose API credentials here.
        # Telethon validates the constructor arguments but never connects.
        super().__init__(
            MemorySession(), getattr(primary, "api_id", None) or 1,
            getattr(primary, "api_hash", None) or "unused",
            flood_sleep_threshold=getattr(primary, "sleep_threshold", 60),
        )
        initialize_caches(self)
        self._sender = _Sender(self, primary)

    @property
    def me(self):
        source = getattr(self._primary, "me", None)
        if source is not self._me_source:
            entity = getattr(source, "raw", None)
            self._needs_full_user = isinstance(entity, raw.types.UserFull)
            if source is None:
                self._me = None
            elif isinstance(entity, (raw.types.User, types.User)):
                self._me = to_telethon(entity)
            else:
                bot = bool(getattr(source, "is_bot", False))
                self._me = types.User(
                    id=source.id, is_self=True, bot=bot, bot_info_version=0 if bot else None,
                    first_name=getattr(source, "first_name", None),
                    last_name=getattr(source, "last_name", None),
                    username=getattr(source, "username", None),
                    phone=getattr(source, "phone_number", None),
                    premium=getattr(source, "is_premium", None),
                    access_hash=getattr(source, "access_hash", None),
                )
            self._me_source = source
        return self._me

    @me.setter
    def me(self, user):
        # Legacy plugins use bot.me = await bot.get_me() to cache the native user.
        source = getattr(self._primary, "me", None)
        if user is not None and not isinstance(user, types.User):
            raise TypeError("Expected a Telethon User")
        if user is not None and user.id != getattr(source, "id", None):
            raise ValueError("The facade identity must match the primary Telegram account")
        self._me_source = source if user is not None else None
        self._me = user
        self._needs_full_user = False

    def _sync_primary(self):
        me = self.me
        previous = self._mb_entity_cache.self_id
        if previous is not None and previous != getattr(me, "id", None):
            self.session = MemorySession()
            initialize_caches(self)
        session = getattr(self._primary, "session", None)
        dc_id = getattr(session, "dc_id", None)
        if dc_id and dc_id != self.session.dc_id:
            self.session.set_dc(dc_id, getattr(session, "server_address", None),
                                getattr(session, "port", None))
        if me is not None:
            self._mb_entity_cache.set_self_user(me.id, bool(me.bot), me.access_hash)
        return me

    @property
    def _self_id(self):
        me = self._sync_primary()
        return me.id if me is not None else None

    def is_connected(self):
        return bool(self._primary.is_connected)

    @property
    def disconnected(self):
        # The network task belongs to the primary. Cancellation of a plugin's
        # waiter must never cancel that task.
        if self._shutdown_task is not None and (not self._shutdown_task.done() or not self.is_connected()):
            return asyncio.shield(self._shutdown_task)
        task = getattr(self._primary, "updates_watchdog_task", None)
        if task is None:
            task = getattr(getattr(self._primary, "session", None), "recv_task", None)
        future = self.loop.create_future()

        def completed(_):
            if not future.done():
                future.set_result(None)

        if task is None or task.done():
            completed(None)
        else:
            task.add_done_callback(completed)
            future.add_done_callback(lambda _: task.remove_done_callback(completed))
        return future

    async def is_user_authorized(self):
        return self.is_connected() and await self.get_me() is not None

    async def is_bot(self):
        self._sync_primary()
        return bool(self._mb_entity_cache.self_bot)

    async def catch_up(self):
        try:
            await self._primary.recover_gaps()
        except pyro_errors.RPCError as exc:
            raise _rpc_error(exc, None) from exc

    def _remember_self(self, users):
        me = self.me
        if me is None or not self._needs_full_user or not utils.is_list_like(users):
            return
        for user in users:
            if isinstance(user, types.User) and user.id == me.id and not user.min:
                self.me = user
                self._mb_entity_cache.set_self_user(user.id, bool(user.bot), user.access_hash)
                break

    async def get_me(self, input_peer=False):
        async with self._control():
            user = self._sync_primary()
            if self.is_connected() and (user is None or self._needs_full_user):
                if self._shutdown_task is not None and not self._shutdown_task.done():
                    return None
                # An opened, authorized Pyrogram session may not yet have me.
                # Only Telegram's response to InputUserSelf identifies its user.
                try:
                    result = await self(functions.users.GetFullUserRequest(types.InputUserSelf()))
                except errors.UnauthorizedError:
                    self._primary.me = None
                    self._sync_primary()
                    return None
                confirmed = next((u for u in result.users if isinstance(u, types.User)
                                  and u.id == result.full_user.id), None)
                if confirmed is None:
                    raise ValueError("Telegram did not return the current account")
                if user is None:
                    user = await self._on_login(confirmed)
                elif user.id != confirmed.id:
                    raise ValueError("The cached primary user differs from its authorized session")
                else:
                    self.me = user = confirmed
            if user is None:
                return None
        self.session.process_entities([user])
        if not input_peer:
            return user
        if user.access_hash is not None:
            return types.InputPeerUser(user.id, user.access_hash)
        peer = await self.get_input_entity(user.id)
        if isinstance(peer, types.InputPeerSelf):
            user, = await self(functions.users.GetUsersRequest([types.InputUserSelf()]))
            return utils.get_input_peer(user, allow_self=False)
        return peer

    async def get_input_entity(self, peer):
        # Use native Telethon casts and cache before asking Pyrogram, which
        # knows peers retained in its persistent session long before startup.
        try:
            return utils.get_input_peer(peer)
        except TypeError:
            pass
        if peer in ("me", "self"):
            return types.InputPeerSelf()
        try:
            return self.session.get_input_entity(peer)
        except ValueError:
            pass

        if isinstance(peer, str):
            username, invite = utils.parse_username(peer)
            if invite:
                return await super().get_input_entity(peer)
            key = username or peer
        else:
            key = utils.get_peer_id(peer)
        try:
            raw = await self._primary.resolve_peer(key)
        except (KeyError, pyro_errors.PeerIdInvalid, pyro_errors.UsernameNotOccupied,
                pyro_errors.UsernameInvalid):
            return await super().get_input_entity(peer)
        except pyro_errors.RPCError as exc:
            raise _rpc_error(exc, None) from exc
        if raw is None:
            return await super().get_input_entity(peer)
        result = to_telethon(raw)
        self.session.process_entities([result])
        return result

    async def _borrow_exported_sender(self, dc_id):
        self._sync_primary()
        if self.session.dc_id == dc_id:
            return self._sender
        # Pyrogram's shared DC pool chooses/reuses its authenticated session.
        # No Telethon exported sender or authorization exchange is involved.
        try:
            async with self._primary.sessions_lock:
                endpoint = await self._primary.get_session(dc_id)
        except pyro_errors.RPCError as exc:
            raise _rpc_error(exc, None) from exc
        return _Sender(self, endpoint)

    _create_exported_sender = _borrow_exported_sender

    async def _return_exported_sender(self, sender):
        # Sessions in Pyrogram's pool are released by the primary on shutdown.
        pass

    def _iter_download(self, *args, **kwargs):
        return managed_file_iterator(super()._iter_download(*args, **kwargs))

    async def _get_cdn_client(self, cdn_redirect):
        """Open the temporary Pyrogram endpoint used by its verified downloader."""
        return await self._primary.get_session(
            cdn_redirect.dc_id, is_cdn=True, temporary=True, export_authorization=False,
        )

    async def __call__(self, request, ordered=False, flood_sleep_threshold=None):
        return await self._invoke(self._sender, request, ordered, flood_sleep_threshold)

    async def _call(self, sender, request, ordered=False, flood_sleep_threshold=None):
        if not isinstance(request, functions.upload.GetFileRequest):
            return await self._invoke(sender, request, ordered, flood_sleep_threshold)

        if request.cdn_supported is None and isinstance(request.location, CdnDownload.locations):
            request.cdn_supported = not await self.is_bot()
        # Native download/iter_download reuse this request for successive
        # ranges. Public raw client(GetFileRequest(...)) returns the redirect.
        try:
            transfer = getattr(request, "_pagermaid_cdn", None)
            if transfer is not None:
                try:
                    return await transfer.read(request.offset, request.limit)
                except pyro_errors.FileTokenInvalid:
                    # Ask the authenticated origin once for a fresh file token.
                    await close_cdn(request)

            result = await self._invoke(sender, request, ordered, flood_sleep_threshold)
            if isinstance(result, types.upload.FileCdnRedirect):
                if self._mb_entity_cache.self_bot:
                    raise ValueError("Telegram CDN file requests are restricted for bot accounts")
                transfer = await CdnDownload.for_request(self, sender, request, result)
                request._pagermaid_cdn = transfer
                return await transfer.read(request.offset, request.limit)
            return result
        except pyro_errors.CDNFileHashMismatch as exc:
            raise errors.CdnFileTamperedError() from exc
        except pyro_errors.RPCError as exc:
            await close_cdn(request)
            raise _rpc_error(exc, request) from exc

    async def _invoke(self, sender, request, ordered, flood_sleep_threshold):
        self._sync_primary()
        multiple = utils.is_list_like(request)
        requests = list(request) if multiple else [request]
        if any(not isinstance(item, TLRequest) for item in requests):
            raise TypeError("You can only invoke requests, not types!")
        if flood_sleep_threshold is None:
            flood_sleep_threshold = self.flood_sleep_threshold

        queries = []
        for item in requests:
            inner = item
            while isinstance(inner, TLRequest):
                await inner.resolve(self, utils)
                inner = getattr(inner, "query", None)
            query = item
            if self._no_updates and not getattr(self._primary, "no_updates", False):
                query = functions.InvokeWithoutUpdatesRequest(item)
            queries.append(to_pyrogram(query))

        options = {}
        if sender is not self._sender or flood_sleep_threshold != getattr(self._primary, "sleep_threshold", 60):
            options["sleep_threshold"] = flood_sleep_threshold

        async def invoke(item, query):
            try:
                raw = await sender.endpoint.invoke(query, **options)
            except pyro_errors.RPCError as exc:
                raise _rpc_error(exc, item) from exc
            result = rpc_result(item, raw)
            self._remember_self(result if isinstance(result, list) else getattr(result, "users", ()))
            self.session.process_entities(result)
            return result

        if not multiple:
            return await invoke(requests[0], queries[0])

        async def capture(item, query):
            try:
                return await invoke(item, query)
            except errors.RPCError as exc:
                return exc

        pairs = zip(requests, queries)
        if ordered:
            values = [await capture(item, query) for item, query in pairs]
        else:
            values = await asyncio.gather(*(capture(item, query) for item, query in pairs))
        exceptions = [v if isinstance(v, errors.RPCError) else None for v in values]
        if any(exceptions):
            results = [None if error else value for value, error in zip(values, exceptions)]
            raise errors.MultiError(exceptions, results, requests)
        return values


def get_client(primary) -> TelegramClient:
    """Return the same in-memory Telethon view for the lifetime of this primary."""
    if isinstance(primary, _Client):
        client = primary
    else:
        with _client_lock:
            client = getattr(primary, "_pagermaid_telethon_client", None)
            if client is None:
                client = primary._pagermaid_telethon_client = _Client(primary)
    client._sync_primary()
    return client


def _entities(source):
    items = source.values() if isinstance(source, Mapping) else source
    return [to_telethon(item) for item in items or ()]


async def _build_events(client, update, users, chats):
    update = to_telethon(update)
    if isinstance(update, types.UpdateShort):
        update = update.update
    users = _entities(users)
    client._remember_self(users)
    await client._preprocess_updates([update], users, _entities(chats))
    return EventBuilderDict(client, update, None)


async def prepare_events(client, update, users, chats):
    """Build one dispatch packet and notify native conversations before handlers.

    The caller owns handler priority and propagation. It can index the returned
    EventBuilderDict repeatedly with any native event builder class.
    """
    client = get_client(client)
    built = await _build_events(client, update, users, chats)
    conversations = [conv for group in client._conversations.values() for conv in group]
    for conv in conversations:
        for builder, callback in (
            (events.NewMessage, conv._on_new_message),
            (events.MessageEdited, conv._on_edit),
            (events.MessageRead, conv._on_read),
        ):
            event = built[builder]
            if event is not None:
                callback(event)
        if conv._custom:
            await conv._check_custom(built)
    return built


async def convert_hook_message(client, message, *, edited=None):
    """Convert a message hook argument to the opposite SDK without dispatching it.

    Ordinary dispatch already has both native views of the same packet. This
    helper also works for message hooks called outside that dispatch context.
    """
    client = get_client(client)
    primary = client._primary
    if isinstance(message, PyroMessage):
        source = message
        if source.raw is None:
            source = await primary.get_messages(source.chat.id, source.id)
        if source is None or source.raw is None:
            raise ValueError("The hook message is no longer available from Telegram")
        msg = to_telethon(source.raw)
        if not isinstance(msg, types.Message):
            raise TypeError("A new or edited Telegram message is required")
        users = {client.me.id: client.me} if client.me is not None else {}
        chats = {}
        for holder in (source.from_user, source.via_bot, source.sender_chat, source.chat):
            raw = getattr(holder, "raw", None)
            if raw is not None:
                entity = to_telethon(raw)
                if isinstance(entity, (types.User, types.UserEmpty)):
                    users[entity.id] = entity
                elif entity.SUBCLASS_OF_ID == types.Chat.SUBCLASS_OF_ID:
                    chats[entity.id] = entity
        if edited is None:
            edited = msg.edit_date is not None
        if isinstance(msg.peer_id, types.PeerChannel):
            kind = types.UpdateEditChannelMessage if edited else types.UpdateNewChannelMessage
        else:
            kind = types.UpdateEditMessage if edited else types.UpdateNewMessage
        built = await _build_events(client, kind(msg, 0, 0), users, chats)
        result = built[events.MessageEdited if edited else events.NewMessage]
    else:
        msg = message.message if isinstance(message, events.NewMessage.Event) else message
        if not isinstance(msg, types.Message):
            raise TypeError("A Pyrogram message or a Telethon new/edited message is required")
        original = getattr(message, "original_update", None)
        entities = dict(getattr(original, "_entities", {}))
        for entity in (await client.get_me(), msg.sender, msg.chat):
            if entity is not None:
                entities[utils.get_peer_id(entity)] = entity
        for peer in (msg.peer_id, msg.from_id):
            if peer is not None and utils.get_peer_id(peer) not in entities:
                entities[utils.get_peer_id(peer)] = await client.get_entity(peer)
        users, chats = {}, {}
        for entity in entities.values():
            bucket = users if isinstance(entity, (types.User, types.UserEmpty)) else chats
            bucket[entity.id] = to_pyrogram(entity, for_parse=True)
        result = await PyroMessage._parse(primary, to_pyrogram(msg, for_parse=True), users, chats)
    for name in ("arguments", "parameter"):
        if hasattr(message, name):
            setattr(result, name, getattr(message, name))
    return result
