"""The Telethon view of the existing Pyrogram client."""

from pathlib import Path

from pagermaid import services as _services, working_dir
from pagermaid.config import Config
from pagermaid.utils import SessionFileManager
from pagermaid.version import pgm_version
from telethon import TelegramClient
from telethon.sessions import StringSession

from ... import modify_pyromod as pyromod
from ...modify_pyromod import listen as _listen  # noqa: F401 - install native methods
from ...modify_pyromod.utils.handler_priority import HandlerList
from ...transport import get_client

__all__ = [
    "bot",
    "Config",
    "pgm_version",
    "SessionFileManager",
    "TelegramClient",
    "StringSession",
    "session",  # noqa: F822 - resolved lazily below
    "client_proxy",  # noqa: F822 - resolved lazily below
    "python_socks",  # noqa: F822 - resolved lazily below
    "pyromod",
]

bot = get_client(_services.bot)
bot.PARENT_DIR = getattr(_services.bot, "PARENT_DIR", Path(working_dir))

# The dispatcher can create the Telethon view before the first Modify plugin
# imports pyromod.listen. Preserve already registered callbacks in that case.
if type(bot._event_builders) is list:
    handlers = HandlerList()
    for entry in bot._event_builders:
        handlers.append(entry)
    bot._event_builders = handlers


def __getattr__(name):
    if name == "python_socks":
        import python_socks

        return python_socks
    if name == "session":
        return bot.session
    if name == "client_proxy":
        if Config.PROXY_ADDRESS and Config.PROXY_PORT:
            import python_socks

            return (
                python_socks.ProxyType.SOCKS5,
                Config.PROXY_ADDRESS,
                int(Config.PROXY_PORT),
            )
        if Config.PROXY_HTTP_ADDRESS and Config.PROXY_HTTP_PORT:
            import python_socks

            return (
                python_socks.ProxyType.HTTP,
                Config.PROXY_HTTP_ADDRESS,
                int(Config.PROXY_HTTP_PORT),
            )
        return None
    raise AttributeError(name)
