from pagermaid import services as _services
from pagermaid.dependence import client, scheduler, sqlite

from ._bot import bot

__all__ = ["bot", "sqlite", "client", "scheduler"]


def get(name: str):
    if name in ("Client", "TelegramClient", "Bot"):
        return bot
    return _services.get(name)
