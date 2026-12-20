"""Discover PagerMaid's built-in modules and enabled, single-file plugins."""

from glob import glob
from os import getcwd, makedirs
from os import sep as sep
from os.path import basename, dirname, isfile
from os.path import exists as exists
from pathlib import Path

from pagermaid.utils import lang, logs


def _python_modules(directory: Path):
    from pagermaid_compat.kernel import scan_plugins
    active, _ = scan_plugins(directory)
    return active


def __list_modules():
    return _python_modules(Path(dirname(__file__)))


def __list_plugins():
    directory = Path(getcwd(), "plugins")
    makedirs(directory, exist_ok=True)
    return _python_modules(directory)


_module_names = __list_modules()
_plugin_names = __list_plugins()
module_list = sorted(_module_names)
plugin_list = sorted(_plugin_names)
module_list_string = ", ".join(module_list)
plugin_list_string = ", ".join(plugin_list)

logs.info(f"{lang('modules_init_loading_modules')}: {module_list_string}")
if plugin_list:
    logs.info(f"{lang('modules_init_loading_plugins')}: {plugin_list_string}")

__all__ = [*_module_names, "module_list", *_plugin_names, "plugin_list"]  # noqa: PLE0604 - discovered names are strings
