from importlib import import_module as _import_module

from ._config_utils import *
from ._eval import *
from ._log import *
from ._package import *
from ._path import *
from ._session_manager import *
from ._sub import *

# Several of these modules import the native bot or register SDK extensions.
# Resolve a historical import only after the caller actually asks for it.
_LEGACY_MODULES = {
    "Message": "pagermaid.enums",
    "client": "pagermaid.dependence",
    "edit_delete": "pagermaid.utils.bot_utils",
    "from_self": "pagermaid.utils.listener",
    "attach_log": "pagermaid.utils.bot_utils",
    "upload_attachment": "pagermaid._legacy",
    "clear_emojis": "pagermaid._legacy",
    "obtain_message": "pagermaid._legacy",
}


def __getattr__(name):
    if name == "__all__":
        # Include existing public attributes (including imported submodules) as
        # well as lazy exports when an older plugin explicitly requests them all.
        return [key for key in __dir__() if not key.startswith("_")]
    if name in _LEGACY_MODULES:
        return getattr(_import_module(_LEGACY_MODULES[name]), name)
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


def __dir__():
    return sorted(set(globals()) | _LEGACY_MODULES.keys())
