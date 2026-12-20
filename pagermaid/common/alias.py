from json import dump as json_dump
from os import sep as sep  # noqa: PLC0414 - public re-export
from pathlib import Path
from tempfile import NamedTemporaryFile
from threading import RLock
from typing import Dict, List  # noqa: UP035 - public v1.5.14 annotations

from pagermaid.common.reload import reload_all
from pagermaid.config import DATA_PATH, Config
from pydantic import BaseModel


class Alias(BaseModel):
    command: str
    alias: str


_alias_lock = RLock()


def _write_aliases(aliases):
    # Replace the complete JSON file so readers never observe a truncated alias list.
    path = DATA_PATH / "alias.json"
    with NamedTemporaryFile(dir=path.parent, delete=False) as pending:
        temp = Path(pending.name)
    try:
        with temp.open("w", encoding="utf-8") as stream:
            json_dump(aliases, stream)
        temp.replace(path)
    finally:
        temp.unlink(missing_ok=True)


def _replace_aliases(aliases):
    _write_aliases(aliases)
    Config.alias_dict.clear()
    Config.alias_dict.update(aliases)


class AliasManager:
    def __init__(self):
        with _alias_lock:
            self.alias_list = [
                Alias(command=key, alias=value) for key, value in Config.alias_dict.items()
            ]

    def get_all_alias(self):
        return self.alias_list

    def get_all_alias_dict(self):
        return [item.model_dump() for item in self.alias_list]

    def get_all_alias_text(self) -> str:
        return "\n".join(f"`{item.command}` > `{item.alias}`" for item in self.alias_list)

    @staticmethod
    def save():
        with _alias_lock:
            _write_aliases(Config.alias_dict)

    @staticmethod
    def delete_alias(source_command: str):
        with _alias_lock:
            aliases = Config.alias_dict.copy()
            del aliases[source_command]
            _replace_aliases(aliases)

    @staticmethod
    def add_alias(source_command: str, to_command: str):
        with _alias_lock:
            aliases = Config.alias_dict.copy()
            aliases[source_command] = to_command
            _replace_aliases(aliases)

    @staticmethod
    async def save_from_web(data: List[Dict]):  # noqa: UP006
        entries = [Alias(**row) for row in data]
        with _alias_lock:
            _replace_aliases({item.command: item.alias for item in entries})
        await reload_all()

    def test_alias(self, message: str) -> str:
        command, space, rest = message.partition(" ")
        for item in self.alias_list:
            if item.command == command:
                return item.alias + space + rest
        return message
