"""Load deployment modules without starting the application or opening a session."""

import sys
from pathlib import Path
from types import ModuleType, SimpleNamespace
from unittest.mock import Mock


def module(name, **members):
    result = ModuleType(name)
    vars(result).update(members)
    sys.modules[name] = result
    return result


def prepare(session=None):
    root = Path.cwd()
    sys.path.insert(0, str(root))
    for name in (
        "pagermaid",
        "pagermaid.common",
        "pagermaid.enums",
        "pagermaid.services",
    ):
        module(name, __path__=[str(root.joinpath(*name.split(".")))])
    jobs = Mock()
    module("pagermaid.dependence", add_delete_message_job=jobs, get_sudo_list=list)
    module(
        "pagermaid.config",
        Config=SimpleNamespace(
            API_ID=1,
            API_HASH="offline",
            STRING_SESSION=None,
            IPV6=False,
            PROXY=None,
            PROXY_ADDRESS=None,
            PROXY_PORT=None,
            PROXY_HTTP_ADDRESS=None,
            PROXY_HTTP_PORT=None,
        ),
    )
    module("pagermaid.version", pgm_version="offline")
    module(
        "pagermaid.utils",
        SessionFileManager=SimpleNamespace(
            get_session_file_stem=lambda: "offline",
            get_session_file_path=lambda: session,
        ),
    )
    return jobs
