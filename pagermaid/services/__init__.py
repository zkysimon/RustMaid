from pagermaid.dependence import sqlite, scheduler, client
from ._bot import bot

__all__ = [
    "bot",
    "sqlite",
    "client",
    "scheduler",
]


_service_names = {
    "Client": "bot",
    "Bot": "bot",
    "SqliteDict": "sqlite",
    "AsyncIOScheduler": "scheduler",
    "AsyncClient": "client",
}


def get(name: str):
    key = _service_names.get(name)
    return globals()[key] if key is not None else None
