"""Hook registration and dispatch belong to the application lifecycle."""

from pagermaid.hook import Hook, HookRunner, hook_functions
from pagermaid.utils import logs
from telethon.events import StopPropagation

from .inject import inject

__all__ = ["Hook", "HookRunner", "StopPropagation", "hook_functions", "inject", "logs"]
