"""Start the single PagerMaid account, web console and plugin runtime."""

import asyncio
from contextlib import suppress
from pathlib import Path
from signal import SIGABRT, SIGINT, SIGTERM
from signal import signal as signal_fn
from sys import modules, path, platform

from pagermaid import _runtime_backend as backend
from pagermaid_compat.health import runtime as health
from pagermaid.common.reload import load_all
from pagermaid.config import Config
from pagermaid.dependence import scheduler
from pagermaid.services import bot
from pagermaid.static import working_dir
from pagermaid.utils import SessionFileManager, lang, logs
from pagermaid.web import web
from pagermaid.web.api.web_login import web_login

# Keep native login helpers after the client and its extensions are initialized.
# isort: split
from pyromod.methods.sign_in_qrcode import start_client

bot.PARENT_DIR = Path(working_dir)
path.insert(1, str(bot.PARENT_DIR / "plugins"))

INITIAL_RETRY_DELAY = 5
MAX_RETRY_DELAY = 120
STABLE_RETRY_RESET_AFTER = 300
RETRYABLE_CONNECTION_ERRORS = (
    OSError,
    ConnectionError,
    TimeoutError,
    asyncio.TimeoutError,
)


async def _wait_or_shutdown(awaitable, shutdown_event):
    operation = asyncio.ensure_future(awaitable)
    shutdown = asyncio.create_task(shutdown_event.wait())
    try:
        done, _ = await asyncio.wait(
            (operation, shutdown), return_when=asyncio.FIRST_COMPLETED
        )
        if operation in done:
            return True, operation.result()
        return False, None
    finally:
        for task in (operation, shutdown):
            if not task.done():
                task.cancel()
        done, pending = await asyncio.wait((operation, shutdown), timeout=1)
        for task in done:
            _consume(task)
        for task in pending:
            task.add_done_callback(_consume)


def _consume(task):
    if not task.cancelled():
        task.exception()


async def _close_before(awaitable, deadline, label):
    task = asyncio.ensure_future(awaitable)
    remaining = (
        None
        if deadline is None
        else max(0, deadline - asyncio.get_running_loop().time())
    )
    done, _ = await asyncio.wait((task,), timeout=remaining)
    if done:
        return task.result()
    task.cancel()
    task.add_done_callback(_consume)
    logs.warning("Shutdown deadline reached for %s", label)
    return None


def _next_delay(delay):
    return min(delay * 2, MAX_RETRY_DELAY)


async def _sleep_for_retry(delay, shutdown_event):
    logs.warning(f"{lang('telegram_retrying')} {delay}s")
    try:
        await asyncio.wait_for(shutdown_event.wait(), delay)
    except asyncio.TimeoutError:
        return True
    return False


def _install_signal_handlers(shutdown_event):
    def stop(_signum, _frame):
        health.begin_stopping()
        shutdown_event.set()
        if web.web_server_task:
            web.web_server_task.cancel()

    for signum in (SIGINT, SIGTERM, SIGABRT):
        signal_fn(signum, stop)


def _log_error(key, error):
    logs.warning(f"{lang(key)}: {type(error).__name__}: {error}")


async def idle(shutdown_event):
    _install_signal_handlers(shutdown_event)
    # RuntimeHealth starts at authorization, including a Web login that occurs
    # after main() has already entered idle. It alone owns post-login reconnects.
    await shutdown_event.wait()


def _discard_invalid_session():
    SessionFileManager.safe_remove_session()
    raise SystemExit()


async def _get_user():
    user = await backend.current_user(bot)
    if backend.is_bot_account(user):
        _discard_invalid_session()
    return user


async def console_bot(shutdown_event):
    delay = INITIAL_RETRY_DELAY
    while not shutdown_event.is_set():
        try:
            logs.info(lang("telegram_connecting"))
            completed, _ = await _wait_or_shutdown(start_client(bot), shutdown_event)
            if not completed:
                return
            bot.me = await _get_user()
        except backend.InvalidAuthKey:
            logs.error(lang("telegram_auth_key_invalid"))
            _discard_invalid_session()
        except RETRYABLE_CONNECTION_ERRORS as error:
            _log_error("telegram_connection_failed", error)
            if not await _sleep_for_retry(delay, shutdown_event):
                return
            delay = _next_delay(delay)
            continue
        logs.info(f"{lang('save_id')} {bot.me.first_name}({bot.me.id})")
        await load_all()
        return


async def web_bot():
    try:
        await web_login.init()
    except backend.InvalidAuthKey:
        logs.error(lang("telegram_auth_key_invalid"))
        _discard_invalid_session()
    if bot.me is None:
        logs.info("Please use web to login, path: web_login .")
    else:
        await _get_user()


async def main():
    logs.info(lang("platform") + platform + lang("platform_load"))
    shutdown_event = web.shutdown_event
    entry = getattr(modules.get("__main__"), "__spec__", None)
    health.attach(
        bot,
        shutdown_event,
        standalone=__name__ == "__main__"
        and getattr(entry, "name", None) == "pagermaid.__main__",
    )
    try:
        if not scheduler.running:
            scheduler.start()
        from pagermaid_compat.dispatcher import install

        backend.prepare_loop(bot)
        install(bot)
        await web.start()
        if Config.WEB_ENABLE and Config.WEB_LOGIN:
            await web_bot()
        else:
            await console_bot(shutdown_event)
            if shutdown_event.is_set():
                return
            logs.info(lang("start"))
        await idle(shutdown_event)
    finally:
        health.begin_stopping()
        deadline = (
            asyncio.get_running_loop().time() + health.shutdown_timeout
            if health.shutdown_timeout
            else None
        )
        await health.close()
        if scheduler.running:
            scheduler.shutdown(wait=False)
        try:
            with suppress(ConnectionError):
                await _close_before(backend.close(bot), deadline, "Telegram client")
        finally:
            if web.web_server_task:
                web.web_server_task.cancel()
                with suppress(asyncio.CancelledError):
                    await _close_before(web.web_server_task, deadline, "Web task")
            if web.web_server:
                with suppress(AttributeError):
                    await _close_before(
                        web.web_server.shutdown(), deadline, "Web server"
                    )


# Older launchers also start the application with import pagermaid.__main__.
if __name__ in {"__main__", "pagermaid.__main__"}:
    try:
        backend.run(bot, main())
    finally:
        health.runner_finished()
