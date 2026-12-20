import asyncio
import sys
from typing import TYPE_CHECKING

from telethon.events import StopPropagation as TelethonStop
from telethon.events.common import EventCommon as TelethonEvent

from pagermaid._dispatch_backend import StopPropagation
from pagermaid.inject import inject as inject  # public plugin export
from pagermaid_compat.context import hook_arguments
from pagermaid.static import hook_functions
from pagermaid.utils import logs

if TYPE_CHECKING:
    from pagermaid.enums import Message


def _register(phase):
    def decorator(function):
        hook_functions[phase].add(function)
        return function

    return decorator


class Hook:
    @staticmethod
    def on_startup():
        """注册一个启动钩子"""
        return _register("startup")

    @staticmethod
    def on_shutdown():
        """注册一个关闭钩子"""
        return _register("shutdown")

    @staticmethod
    def command_preprocessor():
        """注册一个命令预处理钩子"""
        return _register("command_pre")

    @staticmethod
    def command_postprocessor():
        """注册一个命令后处理钩子"""
        return _register("command_post")

    @staticmethod
    def process_error():
        """注册一个错误处理钩子"""
        return _register("process_error")

    @staticmethod
    def load_success():
        """注册一个插件加载完成钩子"""
        return _register("load_plugins_finished")

    @staticmethod
    def reload_preprocessor():
        """注册一个插件重载前处理钩子"""
        return _register("reload_pre")


async def _run_hooks(phase, message, context):
    async def call(hook):
        from pagermaid_compat.plugin_health import run_hook

        async def invoke():
            values = await hook_arguments(message, hook, **context)
            return await hook(**(values or {}))

        return await run_hook(hook, invoke, phase)

    callbacks = tuple(hook_functions[phase])
    if not callbacks:
        return
    # Finish every callback while its event context is still alive, even when
    # another hook stops propagation or fails during SDK argument injection.
    results = await asyncio.gather(
        *(call(hook) for hook in callbacks), return_exceptions=True
    )
    for result in results:
        if isinstance(result, (StopPropagation, TelethonStop)):
            signal = (
                TelethonStop if isinstance(message, TelethonEvent) else StopPropagation
            )
            if isinstance(result, signal):
                raise result
            raise signal from result
    for result in results:
        if isinstance(result, BaseException):
            raise result


async def _lifecycle(phase, label, message=None):
    try:
        await _run_hooks(phase, message, {})
    except Exception as exc:
        logs.info(f"[{label}]: {type(exc)}: {exc}")


async def _command_hooks(phase, message, **context):
    try:
        await _run_hooks(phase, message, context)
    except (StopPropagation, TelethonStop):
        raise
    except Exception as exc:
        logs.info(f"[{phase}]: {type(exc)}: {exc}")


class HookRunner:
    @staticmethod
    async def startup():
        await _lifecycle("startup", "startup")

    @staticmethod
    async def shutdown(message: "Message"):
        await _lifecycle("shutdown", "shutdown", message)

    @staticmethod
    async def command_pre(message: "Message", command, sub_command):
        await _command_hooks(
            "command_pre", message, command=command, sub_command=sub_command
        )

    @staticmethod
    async def command_post(message: "Message", command, sub_command):
        await _command_hooks(
            "command_post", message, command=command, sub_command=sub_command
        )

    @staticmethod
    async def process_error_exec(
        message: "Message", command, exc_info: BaseException, exc_format: str
    ):
        try:
            await _command_hooks(
                "process_error",
                message,
                command=command,
                exc_info=exc_info,
                exc_format=exc_format,
            )
        except SystemExit:
            await HookRunner.shutdown(message)
            sys.exit(0)

    @staticmethod
    async def load_success_exec():
        await _lifecycle("load_plugins_finished", "load_success_exec")

    @staticmethod
    async def reload_pre_exec():
        await _lifecycle("reload_pre", "reload_pre_exec")
