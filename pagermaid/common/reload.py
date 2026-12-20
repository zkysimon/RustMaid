"""Startup and hot reload of PagerMaid modules and plugins."""

import asyncio
import contextlib
import importlib
import os  # noqa: F401 - historical public import
from contextvars import ContextVar

import pagermaid.config
import pagermaid.modules
from pagermaid.common._plugin_backend import reset_runtime
from pagermaid.common._plugin_imports import local_imports
from pagermaid.common.plugin import plugin_manager
from pagermaid.dependence import scheduler
from pagermaid.hook import HookRunner
from pagermaid.services import bot
from pagermaid.static import (
    all_permissions,
    help_messages,
    hook_functions,
    read_context,
)
from pagermaid.utils import lang, logs

_lifecycle_lock = asyncio.Lock()
_lifecycle_finished = ContextVar("plugin_lifecycle_finished", default=None)


def _import_all():
    from pagermaid_compat.health import runtime
    runtime.isolated_imports.intersection_update(pagermaid.modules.plugin_list)
    for name in pagermaid.modules.module_list.copy():
        try:
            importlib.import_module(f"pagermaid.modules.{name}")
        except BaseException as exception:  # noqa: BLE001 - imports may raise SystemExit
            logs.info(
                f"{lang('module')} {name} {lang('error')}: {type(exception)}: {exception}"
            )
    for name in pagermaid.modules.plugin_list.copy():
        try:
            importlib.import_module(f"plugins.{name}")
        except BaseException as exception:  # noqa: BLE001 - imports may raise SystemExit
            logs.info(f"{lang('module')} {name} {lang('error')}: {exception}")
            pagermaid.modules.plugin_list.remove(name)


@contextlib.asynccontextmanager
async def _lifecycle():
    # A hook may call reload from a child task that its own lifecycle is awaiting.
    enclosing = _lifecycle_finished.get()
    if enclosing is not None and not enclosing.is_set():
        yield False
        return
    async with _lifecycle_lock:
        finished = asyncio.Event()
        token = _lifecycle_finished.set(finished)
        try:
            yield True
        finally:
            finished.set()
            _lifecycle_finished.reset(token)


async def reload_all():
    async with _lifecycle() as run:
        if not run:
            return
        await HookRunner.reload_pre_exec()
        read_context.clear()
        reset_runtime(bot, scheduler)
        from pagermaid_compat.transport import get_client
        from pagermaid._dispatch import clear_registrations

        get_client(bot)._event_builders.clear()
        clear_registrations()
        previous_modules = pagermaid.modules.module_list.copy()
        previous_plugins = pagermaid.modules.plugin_list.copy()
        importlib.reload(pagermaid.config)
        from pagermaid_compat.plugin_health import reset as reset_plugin_health

        reset_plugin_health(bot)
        importlib.reload(pagermaid.modules)
        help_messages.clear()
        all_permissions.clear()
        for functions in hook_functions.values():
            functions.clear()

        with local_imports(
            pagermaid.modules, previous_modules, previous_plugins, reload=True
        ):
            _import_all()
        plugin_manager.load_local_plugins()
        plugin_manager.save_local_version_map()
        await HookRunner.load_success_exec()


async def load_all():
    from pagermaid_compat.dispatcher import install

    from pagermaid_compat.health import runtime as health

    install(bot)
    health.authorized(bot)
    async with _lifecycle() as run:
        if not run:
            return
        with local_imports(pagermaid.modules):
            _import_all()
        plugin_manager.load_local_plugins()
        await HookRunner.load_success_exec()
        await HookRunner.startup()
