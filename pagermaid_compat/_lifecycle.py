"""Telethon lifecycle contracts implemented on the managed Pyrogram connection."""

import asyncio
from contextlib import asynccontextmanager
from contextvars import Context
from datetime import datetime, timezone
from functools import wraps
from threading import current_thread

from pyrogram import raw
from pyrogram.storage import UpdateState
from pyrogram.types import User
from telethon import TelegramClient, errors, functions, types, utils
from telethon.tl.custom import QRLogin

from ._tl import to_pyrogram
from .context import _current
from .health import runtime as health
from .plugin_health import in_callback


def _running_loop():
    try:
        return asyncio.get_running_loop()
    except RuntimeError:
        return None


def _dialed_proxy(proxy_type, addr, port, rdns=True, username=None, password=None):
    # The pinned Pyrogram transport dials Telegram DCs by IP. Its proxy
    # configuration has no DNS-resolution switch for hostname destinations.
    scheme = getattr(proxy_type, "name", proxy_type)
    scheme = {1: "socks4", 2: "socks5", 3: "http"}.get(scheme, scheme)
    if not isinstance(scheme, str) or scheme.lower() not in {
        "socks4",
        "socks5",
        "http",
    }:
        raise ValueError("Unknown SOCKS/HTTP proxy type")
    return {
        "scheme": scheme.lower(),
        "hostname": addr,
        "port": port,
        "username": username,
        "password": password,
    }


class _ManagedQR(QRLogin):
    """Keep Telethon's QR object and complete the exchange on its original primary."""

    def __init__(self, client, ignored_ids):
        super().__init__(client, ignored_ids)
        self._session = client._primary.session

    def _check_session(self):
        client = self._client
        client._check_stopping()
        if not client.is_connected() or client._primary.session is not self._session:
            raise ConnectionError("The QR login connection has changed")
        if client.me is not None:
            raise ValueError("The primary is already signed in")

    async def recreate(self):
        async with self._client._control():
            self._check_session()
            await super().recreate()

    async def wait(self, timeout=None):
        client = self._client
        self._check_session()
        result = self._resp
        if isinstance(result, types.auth.LoginToken):
            if timeout is None:
                timeout = (result.expires - datetime.now(timezone.utc)).total_seconds()
            await client._wait_login_token(timeout)
        async with client._control():
            self._check_session()
            if isinstance(result, types.auth.LoginToken):
                result = await client(self._request)
            if isinstance(result, types.auth.LoginTokenMigrateTo):
                await client._switch_dc(result.dc_id)
                self._session = client._primary.session
                result = await client(
                    functions.auth.ImportLoginTokenRequest(result.token)
                )
            if not isinstance(result, types.auth.LoginTokenSuccess):
                raise TypeError(
                    f"Unexpected QR login response: {type(result).__name__}"
                )
            return await client._on_login(result.authorization.user)


class ManagedLifecycle:
    def _init_lifecycle(self):
        self._control_lock = asyncio.Lock()
        self._control_owner = None
        self._initializing = None
        self._shutdown_task = None
        self._shutdown_logout = False
        self._stop_accepted = None
        self._qr_waiter = None

    @asynccontextmanager
    async def _control(self):
        # Native start/sign_in/send_code_request call each other, including
        # retrying a code request on the same task. Serialize other callers.
        task = asyncio.current_task()
        if self._control_owner is task:
            yield
            return
        async with self._control_lock:
            self._control_owner = task
            try:
                yield
            finally:
                self._control_owner = None

    def _check_stopping(self):
        if self._shutdown_task is not None and not self._shutdown_task.done():
            raise ConnectionError("The primary Pyrogram client is shutting down")

    def _on_owner_loop(self, call, *args, **kwargs):
        owner = getattr(self._primary, "_loop", None)
        caller = _running_loop()
        if owner is None or not owner.is_running() or caller is owner:
            return call(*args, **kwargs)

        # A synchronous Pyrogram handler may run in its executor. Dispatch
        # to the actual owner loop without driving any network task elsewhere.
        async def run():
            return await call(*args, **kwargs)

        future = asyncio.run_coroutine_threadsafe(run(), owner)
        return future.result() if caller is None else asyncio.wrap_future(future)

    @wraps(TelegramClient.start)
    def start(self, *args, **kwargs):
        return self._on_owner_loop(super().start, *args, **kwargs)

    async def __aenter__(self):
        self._check_stopping()
        # A plugin borrows the shared view. Multiple or nested contexts have
        # no individual sender, authorization or dispatcher to dispose of.
        if self.is_connected() and self._primary.is_initialized and self.me is not None:
            return self
        return await self.start()

    async def __aexit__(self, *args):
        return None

    async def _start(self, *args, **kwargs):
        self._check_stopping()
        if getattr(self._primary, "_loop", None) is None:
            self._primary._loop = asyncio.get_running_loop()
        result = await super()._start(*args, **kwargs)
        async with self._control():
            self._check_stopping()
            pending = None
            if not self._primary.is_initialized:
                pending = self._initializing
                if pending is None or pending.done():
                    pending = self._initializing = Context().run(
                        self.loop.create_task, self._initialize_primary()
                    )
        # A Pyrogram start callback may itself call lifecycle methods. It
        # must be able to acquire the lock and must never wait for itself.
        if pending is not None and pending is not asyncio.current_task():
            await asyncio.shield(pending)
        self._check_stopping()
        if not self.is_connected():
            raise ConnectionError("The primary was disconnected during startup")
        if self._primary.is_initialized:
            health.authorized(self._primary)
        return result

    async def _initialize_primary(self):
        primary = self._primary
        if primary.takeout and not self.me.bot and not primary.takeout_id:
            primary.takeout_id = (
                await primary.invoke(raw.functions.account.InitTakeoutSession())
            ).id
        if not await primary.storage.get_update_states(0):
            state = await primary.invoke(raw.functions.updates.GetState())
            await primary.storage.set_update_state(
                UpdateState(0, state.pts, state.qts, state.date, state.seq)
            )
            await primary.storage.save()
        await primary.initialize()

    async def connect(self):
        async with self._control():
            self._check_stopping()
            if not self.is_connected():
                primary = self._primary
                primary._loop = asyncio.get_running_loop()
                primary._rebuild_loop_bound_state()
                await primary.connect()
                # A cached user can outlive a disconnected/replaced session.
                primary.me = None
                self._shutdown_task = None
            self._sync_primary()

    def _inside_worker(self):
        views = _current.get()
        if in_callback(self._primary) or (
            views is not None and views.active and views.primary is self._primary
        ):
            return True
        if current_thread() in getattr(self._primary.executor, "_threads", ()):
            return True
        if _running_loop() is None:
            return False
        task = asyncio.current_task()
        return (
            task in (self._initializing, self._shutdown_task)
            or task in self._primary.dispatcher.handler_worker_tasks
        )

    @wraps(TelegramClient.disconnect, assigned=("__annotations__",))
    def disconnect(self):
        """Stop the shared primary; worker callers release their callback before the drain."""
        return self._on_owner_loop(
            self._disconnect_wrapper, self._inside_worker(), current_thread()
        )

    def _disconnect_wrapper(self, deferred, caller):
        loop = self.loop
        coro = self._request_stop(logout=False, deferred=deferred, caller=caller)
        if loop.is_running():
            return asyncio.shield(loop.create_task(coro))
        return loop.run_until_complete(coro)

    @wraps(TelegramClient.log_out, assigned=("__annotations__",))
    async def log_out(self) -> bool:
        """Revoke the active primary authorization and clean up its selected storage."""
        return await self._on_owner_loop(
            self._request_stop,
            logout=True,
            deferred=self._inside_worker(),
            caller=current_thread(),
        )

    async def _request_stop(self, *, logout, deferred, caller=None):
        # ThreadPoolExecutor can run the first callback before submit() adds
        # its thread to _threads. Check again on the owner loop after submit.
        deferred = deferred or caller in getattr(self._primary.executor, "_threads", ())
        async with self._control():
            task = self._shutdown_task
            if task is None or task.done():
                self._shutdown_logout = logout
                self._stop_accepted = self.loop.create_future()
                operation = self._stop_owner(
                    logout,
                    self._primary.session,
                    self._primary.storage,
                    self._stop_accepted,
                )
                # Shutdown belongs to the account. Do not charge its cleanup or
                # its SDK executor jobs to the plugin that asked for it.
                task = self._shutdown_task = Context().run(
                    self.loop.create_task, operation
                )
                if deferred:
                    task.add_done_callback(self._report_shutdown_error)
            elif logout and not self._shutdown_logout:
                raise ConnectionError("A disconnect is already in progress")
            accepted = self._stop_accepted
        if deferred:
            done, _ = await asyncio.wait(
                (task, accepted), return_when=asyncio.FIRST_COMPLETED
            )
            result = task.result() if task in done else accepted.result()
        else:
            result = await asyncio.shield(task)
        if not logout and result is False:
            # A simultaneous logout was rejected. The explicit request to
            # disconnect still needs to stop the transport.
            return await self._request_stop(
                logout=False, deferred=deferred, caller=caller
            )
        return result if logout else None

    async def _stop_owner(self, logout, session, storage, accepted):
        primary = self._primary
        async with health.managed_stop(primary):
            if primary.session is not session or primary.storage is not storage:
                raise ConnectionError("The primary session changed before shutdown")
            if logout:
                if not self.is_connected():
                    raise ConnectionError("The primary Pyrogram client is disconnected")
                try:
                    result = await self(functions.auth.LogOutRequest())
                except errors.RPCError:
                    return False
                if not isinstance(result, types.auth.LoggedOut):
                    raise TypeError("Unexpected response to auth.logOut")
                if primary.session is not session or primary.storage is not storage:
                    raise ConnectionError("The primary session changed during logout")
                primary.me = None
                self._sync_primary()
            # A worker can return to its queue only after the intended action
            # was accepted. No worker waits for the dispatcher to join itself.
            accepted.set_result(True)
            if self._initializing is not None and not self._initializing.done():
                await asyncio.gather(self._initializing, return_exceptions=True)
            await self._finish_stop(logout, session, storage)
            return True

    def _report_shutdown_error(self, task):
        if not task.cancelled() and (exc := task.exception()) is not None:
            self._log[__name__].error("Deferred primary shutdown failed", exc_info=exc)

    async def _finish_stop(self, logout, session, storage):
        primary = self._primary
        if primary.session is not session or primary.storage is not storage:
            raise ConnectionError("The primary session changed before shutdown")
        if self._qr_waiter is not None and not self._qr_waiter.done():
            self._qr_waiter.set_exception(ConnectionError("QR login disconnected"))
        if primary.is_initialized:
            await primary.terminate(clear_handlers=False)
        if primary.is_connected:
            await primary.disconnect()
        if primary.is_connected or primary.storage is not storage:
            raise ConnectionError("The primary session changed during shutdown")
        primary.me = None
        self._initializing = None
        self._phone = None
        self._phone_code_hash.clear()
        self._sync_primary()
        if logout:
            await storage.delete()

    @wraps(TelegramClient.set_proxy)
    def set_proxy(self, proxy):
        if isinstance(proxy, dict) and "scheme" not in proxy:
            setting = _dialed_proxy(**proxy)
        elif isinstance(proxy, (list, tuple)):
            if (
                len(proxy) == 3
                and isinstance(proxy[1], int)
                and isinstance(proxy[0], str)
            ):
                setting = {
                    "scheme": "mtproxy",
                    "hostname": proxy[0],
                    "port": proxy[1],
                    "secret": proxy[2],
                }
            else:
                setting = _dialed_proxy(*proxy)
        else:
            setting = proxy
        # The SDK validates/normalizes this and reads it at each (re)connect.
        self._primary.proxy = setting
        self._proxy = proxy

    def _api_credentials(self):
        if not self._primary.api_id or not self._primary.api_hash:
            raise ValueError("The primary API ID and hash are required for a new login")
        self.api_id, self.api_hash = int(self._primary.api_id), self._primary.api_hash

    @wraps(TelegramClient.sign_in)
    async def sign_in(
        self,
        phone=None,
        code=None,
        *,
        password=None,
        bot_token=None,
        phone_code_hash=None,
    ):
        async with self._control():
            self._check_stopping()
            if bot_token and self.me is None:
                if (user := await self.get_me()) is not None:
                    return user
                self._api_credentials()
            # Telethon submits the actual code/2FA/bot-token RPC over our
            # sender. Only an auth.Authorization can commit the returned user.
            params = {
                "password": password,
                "bot_token": bot_token,
                "phone_code_hash": phone_code_hash,
            }
            try:
                return await super().sign_in(phone, code, **params)
            except (
                errors.UserMigrateError,
                errors.PhoneMigrateError,
                errors.NetworkMigrateError,
            ) as exc:
                await self._switch_dc(exc.new_dc)
                return await super().sign_in(phone, code, **params)

    # sign_up inherits TelegramClient's exact public signature and its
    # documented ValueError for third-party account creation.

    @wraps(TelegramClient.send_code_request)
    async def send_code_request(self, phone, *, force_sms=False, _retry_count=0):
        async with self._control():
            self._check_stopping()
            user = await self.get_me()
            if user is not None and (
                not user.phone or utils.parse_phone(phone) != user.phone
            ):
                raise ValueError(
                    "The primary is already authorized for a different login"
                )
            self._api_credentials()
            try:
                return await super().send_code_request(
                    phone, force_sms=force_sms, _retry_count=_retry_count
                )
            except (errors.PhoneMigrateError, errors.NetworkMigrateError) as exc:
                await self._switch_dc(exc.new_dc)
                return await super().send_code_request(
                    phone, force_sms=force_sms, _retry_count=_retry_count
                )

    async def _on_login(self, user):
        if self.me is not None and self.me.id != user.id:
            raise ValueError("The primary account changed during login")
        primary = self._primary
        parsed = await User._parse(primary, to_pyrogram(user, for_parse=True))
        await primary.storage.user_id(user.id)
        await primary.storage.is_bot(bool(user.bot))
        await primary.storage.save()
        primary.me = parsed
        self.me = user
        self._sync_primary()
        return user

    @wraps(TelegramClient.qr_login)
    async def qr_login(self, ignored_ids=None):
        async with self._control():
            self._check_stopping()
            if await self.get_me() is not None:
                raise ValueError("QR login requires an unsigned-in primary session")
            if self._primary.no_updates:
                raise ValueError("QR login requires Telegram updates")
            self._api_credentials()
            login = _ManagedQR(self, ignored_ids or [])
            await login.recreate()
            return login

    async def _wait_login_token(self, timeout):
        # Before initialize(), Pyrogram receives updates but its dispatcher
        # drops them. Observe the notification at its regular input; preserve
        # dispatch for every update, including the login notification itself.
        primary = self._primary
        if self._qr_waiter is not None:
            raise RuntimeError("Another QR login is waiting on this primary")
        waiter = self._qr_waiter = self.loop.create_future()
        original = primary.handle_updates
        overridden = "handle_updates" in vars(primary)

        async def observe(envelope):
            if isinstance(envelope, raw.types.UpdateShort):
                updates = (envelope.update,)
            elif isinstance(envelope, (raw.types.Updates, raw.types.UpdatesCombined)):
                updates = envelope.updates
            else:
                updates = (envelope,)
            if not waiter.done() and any(
                isinstance(x, raw.types.UpdateLoginToken) for x in updates
            ):
                waiter.set_result(None)
            return await original(envelope)

        primary.handle_updates = observe
        try:
            await asyncio.wait_for(waiter, timeout)
        finally:
            self._qr_waiter = None
            if primary.handle_updates is observe:
                if overridden:
                    primary.handle_updates = original
                else:
                    del primary.handle_updates

    async def _switch_dc(self, new_dc):
        primary = self._primary
        if await self.get_me() is not None:
            raise ValueError(
                "Login DC migration requires an unsigned-in primary session"
            )
        # Follow Kurigram's login migration using its DC selection and session
        # factory. Stop the previous endpoint before opening the replacement.
        dc = await primary.get_dc_option(new_dc, ipv6=primary.ipv6)
        await primary.session.stop()
        try:
            primary.session = await primary.get_session(
                dc_id=new_dc,
                server_address=dc.ip_address,
                port=dc.port,
                export_authorization=False,
                temporary=True,
            )
            await primary.storage.dc_id(new_dc)
            await primary.storage.server_address(dc.ip_address)
            await primary.storage.port(dc.port)
            await primary.storage.auth_key(primary.session.auth_key)
            await primary.storage.save()
        except BaseException:
            await self._request_stop(logout=False, deferred=True)
            raise
