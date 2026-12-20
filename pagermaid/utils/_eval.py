import contextlib
import os
import shlex

from importlib import invalidate_caches
from importlib.util import find_spec
from sys import executable
from asyncio import create_subprocess_shell
from asyncio.subprocess import PIPE
from typing import Optional

from pagermaid.utils._package import install_package

try:
    import pwd
except ImportError:
    pwd = None


async def execute(command, pass_error=True):
    """Executes command and returns output, with the option of enabling stderr."""

    shell_command = None
    if pwd is not None:
        with contextlib.suppress(Exception):
            user_shell = pwd.getpwuid(os.getuid()).pw_shell
            if user_shell:
                shell_command = f"{user_shell} -l -c {shlex.quote(command)}"
    if not shell_command:
        shell_command = command

    executor = await create_subprocess_shell(
        shell_command, stdout=PIPE, stderr=PIPE, stdin=PIPE
    )

    stdout, stderr = await executor.communicate()
    if pass_error:
        try:
            result = str(stdout.decode().strip()) + str(stderr.decode().strip())
        except UnicodeDecodeError:
            result = str(stdout.decode("gbk").strip()) + str(
                stderr.decode("gbk").strip()
            )
    else:
        try:
            result = str(stdout.decode().strip())
        except UnicodeDecodeError:
            result = str(stdout.decode("gbk").strip())
    return result


def pip_install(
    package: str, version: Optional[str] = "", alias: Optional[str] = ""
) -> bool:
    """Install the distribution if its importable module is missing."""
    module = alias or package

    def available():
        try:
            return find_spec(module) is not None
        except ModuleNotFoundError:
            # Looking up a dotted name imports its parent package first.
            return False

    if not available():
        install_package([f"{package}{version or ''}"], executable)
        invalidate_caches()
        return available()
    return True
