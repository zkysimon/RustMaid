"""Load the installed startup migrations before loading configuration."""

import pkgutil
from importlib import import_module as _import_module
from pathlib import Path

from pagermaid.common._backup_recovery import replay_pending as _replay_pending

_replay_pending()

for _, file, _ in pkgutil.iter_modules([str(Path(__file__).resolve().parent)]):
    _import_module(f".{file}", __name__)
