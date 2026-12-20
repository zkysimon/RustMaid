"""Disposable data and imports for testing services before the Telegram client starts."""

import os
import shutil
import sys
from contextlib import ExitStack, contextmanager
from importlib.util import find_spec
from pathlib import Path
from tempfile import TemporaryDirectory
from types import ModuleType
from unittest.mock import patch

# Resolve the product on the test process's import path. This also lets the same
# cases run with only the packaged release on a fresh interpreter's import path.
PRODUCT = Path(find_spec("pagermaid").origin).resolve().parents[1]


def _product_modules():
    return [n for n in sys.modules if n == "pagermaid" or n.startswith("pagermaid.")]


@contextmanager
def service_instance(*, first_run=False):
    """Load real service modules without the package initializers that open the live DB."""
    with (
        TemporaryDirectory(prefix="pagermaid-services-") as scratch,
        ExitStack() as stack,
    ):
        stack.callback(os.chdir, Path.cwd())
        os.chdir(scratch)
        data = Path("data")
        data.mkdir()
        Path("plugins").mkdir()
        catalogs = Path("languages/built-in")
        catalogs.mkdir(parents=True)
        shutil.copyfile(PRODUCT / catalogs / "en.yml", catalogs / "en.yml")
        template = Path("config.gen.yml")
        shutil.copyfile(PRODUCT / template, template)
        if not first_run:
            shutil.copyfile(template, data / "config.yml")

        env = {
            key: value
            for key, value in os.environ.items()
            if key.upper()
            not in {
                "API_ID",
                "API_HASH",
                "STRING_SESSION",
                "QRCODE_LOGIN",
                "MIXPANEL_API",
            }
            and not key.upper().startswith(
                ("PGM_", "WEB_", "SENTRY_", "REDIS_", "PAGERMAID_")
            )
        }
        env.update(
            API_ID="12345",
            API_HASH="00" * 16,
            PGM_LANGUAGE="en",
            PGM_LOG="false",
            PGM_ERROR_REPORT="false",
            PGM_ALLOW_ANALYTIC="false",
            WEB_ENABLE="false",
            WEB_LOGIN="false",
            SENTRY_DSN="",
        )
        stack.enter_context(patch.dict(os.environ, env, clear=True))
        for operation in (
            "socket.getaddrinfo",
            "socket.socket.connect",
            "socket.socket.connect_ex",
        ):
            blocked = stack.enter_context(
                patch(operation, side_effect=AssertionError(operation))
            )
            stack.callback(blocked.assert_not_called)
        previous = {name: sys.modules.pop(name) for name in _product_modules()}

        def restore_imports():
            for name in _product_modules():
                del sys.modules[name]
            sys.modules.update(previous)

        stack.callback(restore_imports)
        for name in ("pagermaid", "pagermaid.utils"):
            package = ModuleType(name)
            package.__path__ = [str(PRODUCT.joinpath(*name.split(".")))]
            sys.modules[name] = package
        sys.modules["pagermaid"].module_dir = str(PRODUCT / "pagermaid")
        yield Path(scratch).resolve()
