"""Optional error reporting for both native Telegram clients."""

import hashlib
import sys
from pathlib import Path
from subprocess import DEVNULL, PIPE, run
from time import time

import sentry_sdk
from sentry_sdk.integrations.httpx import HttpxIntegration

from pagermaid.config import Config
from pagermaid.enums import Client, Message
from pagermaid.hook import Hook
from pagermaid.utils import SessionFileManager
from pagermaid.version import pgm_pyrogram, pgm_version

if pgm_pyrogram:
    from pyrogram import errors as _errors

    Unauthorized, UsernameInvalid = _errors.Unauthorized, _errors.UsernameInvalid
    _session_errors = (
        _errors.AuthKeyInvalid,
        _errors.AuthKeyUnregistered,
        _errors.SessionExpired,
        _errors.SessionRevoked,
        _errors.UserDeactivated,
        _errors.UserDeactivatedBan,
    )
else:
    from telethon import errors as _errors

    UnauthorizedError, UsernameInvalidError = (
        _errors.UnauthorizedError,
        _errors.UsernameInvalidError,
    )
    _session_errors = (
        _errors.AuthKeyInvalidError,
        _errors.AuthKeyUnregisteredError,
        _errors.SessionExpiredError,
        _errors.SessionRevokedError,
        _errors.UserDeactivatedError,
        _errors.UserDeactivatedBanError,
    )


def _release_id():
    release = Path(__file__).resolve().parents[2]
    checkout = release
    if (
        release.parent.name == "build"
        and (release.parent.parent / "build.py").is_file()
    ):
        checkout = release.parent.parent
    if (checkout / ".git").exists():
        try:
            result = run(
                ["git", "rev-parse", "HEAD"],
                cwd=checkout,
                stdout=PIPE,
                stderr=DEVNULL,
                text=True,
                check=False,
            )
        except OSError:
            pass
        else:
            if not result.returncode and result.stdout.strip():
                return result.stdout.strip()
    manifest = release / ".pagermaid-build.json"
    try:
        content = manifest.read_text(encoding="utf-8").encode("utf-8")
    except (OSError, UnicodeError):
        return pgm_version
    return f"{pgm_version}+{hashlib.sha256(content).hexdigest()[:12]}"


def sentry_before_send(event, hint):
    global sentry_sdk_report_time
    exc_info = hint.get("exc_info")
    if exc_info and isinstance(exc_info[1], _session_errors):
        SessionFileManager.safe_remove_session()
        sys.exit(1)
    previous, sentry_sdk_report_time = sentry_sdk_report_time, time()
    return event if sentry_sdk_report_time > previous + 30 else None


sentry_sdk_report_time = time()
sentry_sdk_git_hash = _release_id()

if Config.ERROR_REPORT:
    sentry_sdk.init(
        Config.SENTRY_API,
        traces_sample_rate=1.0,
        release=sentry_sdk_git_hash,
        before_send=sentry_before_send,
        environment="production",
        integrations=[HttpxIntegration()],
    )
else:
    sentry_sdk.init(dsn="", release=sentry_sdk_git_hash, default_integrations=False)


@Hook.on_startup()
async def sentry_init_id(bot: Client):
    if not bot.me:
        bot.me = await bot.get_me()
    data = {"id": bot.me.id, "name": bot.me.first_name, "ip_address": "{{auto}}"}
    if bot.me.username:
        data["username"] = bot.me.username
    sentry_sdk.set_user(data)


@Hook.process_error()
async def sentry_report(message: Message, command, exc_info, **_):
    if not Config.ERROR_REPORT:
        return
    if pgm_pyrogram:
        sender = message.sender_chat or message.from_user
        sender_id = sender.id if sender else ""
        chat_id = message.chat.id
    else:
        sender_id = message.sender_id
        chat_id = message.chat_id
    sentry_sdk.set_context(
        "Target",
        {"ChatID": str(chat_id), "UserID": str(sender_id), "Msg": message.text or ""},
    )
    if command:
        sentry_sdk.set_tag("com", command)
    sentry_sdk.capture_exception(exc_info)
