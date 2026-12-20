"""Update this PagerMaid checkout or rebuild its managed release from local source."""

import asyncio
import json
import os
import subprocess
import sys
from pathlib import Path
from threading import Lock

from pagermaid.utils._eval import execute
from pagermaid.utils._package import (
    package_install_command,
    package_install_shell_command,
)

__all__ = ["execute", "package_install_shell_command", "update"]

_UPDATE_LOCK = Lock()
_MANIFEST = ".pagermaid-build.json"
_SOURCE_MARKERS = (
    "build.py",
    "requirements.txt",
    "pagermaid/__main__.py",
    "pagermaid/common/update.py",
    "pagermaid_compat/context.py",
    "native/router.cpp",
    "tools/native_build.py",
)

_UPSTREAM_MARKERS = (*_SOURCE_MARKERS, "pyproject.toml", "uv.lock")


def _git(directory: Path, *args: str) -> str:
    # A service started by a Git hook can inherit another worktree or index.
    env = os.environ.copy()
    for name in ("GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE"):
        env.pop(name, None)
    result = subprocess.run(
        ["git", *args],
        cwd=directory,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        check=True,
    )
    return os.fsdecode(result.stdout).rstrip("\r\n")


def _check_manifest(release: Path) -> None:
    manifest = release / _MANIFEST
    if manifest.is_symlink() or not manifest.is_file():
        raise RuntimeError(
            f"This deployment needs the {_MANIFEST} produced by build.py."
        )
    try:
        data = json.loads(manifest.read_bytes())
    except (ValueError, OSError) as error:
        raise RuntimeError(
            f"Cannot read the PagerMaid build manifest: {manifest}"
        ) from error
    if (
        not isinstance(data, dict)
        or data.get("format") != 2
        or data.get("product") != "PagerMaid"
    ):
        raise RuntimeError("Expected a manifest from a unified PagerMaid release.")
    files = data.get("files")
    if (
        not isinstance(files, dict)
        or not all(name in files for name in _SOURCE_MARKERS)
        or any(
            not isinstance(value, str)
            or len(value) != 64
            or any(char not in "0123456789abcdef" for char in value)
            for value in files.values()
        )
    ):
        raise RuntimeError("Expected a manifest from a unified PagerMaid release.")


def _check_source(root: Path) -> None:
    if not all(
        (root / name).is_file() and (root / name).resolve() == root / name
        for name in _SOURCE_MARKERS
    ):
        raise RuntimeError("Cannot identify the unified PagerMaid source directory.")


def _source(release: Path) -> Path:
    for name in ("requirements.txt", "pagermaid/__main__.py"):
        path = release / name
        if not path.is_file() or path.resolve() != path:
            raise RuntimeError("Cannot identify the running PagerMaid deployment.")
    configured = os.environ.get("PAGERMAID_SOURCE_DIR")
    if configured:
        root = Path(configured)
        if not root.is_absolute():
            raise RuntimeError(
                "PAGERMAID_SOURCE_DIR must be an absolute local directory."
            )
        root = root.resolve()
    elif (release / ".git").exists():
        _check_source(release)
        return release
    elif (
        release.parent.name == "build"
        and release.name == "PagerMaid"
        and (release.parent.parent / "build.py").is_file()
    ):
        root = release.parent.parent
    elif not os.path.lexists(release / _MANIFEST):
        _check_source(release)
        return release
    else:
        raise RuntimeError(
            "Set PAGERMAID_SOURCE_DIR to the source of this PagerMaid release."
        )

    _check_manifest(release)
    if (
        root.is_relative_to(release)
        or release == root / "build"
        or any(
            release.is_relative_to(root / directory)
            for directory in (
                ".git",
                ".venv",
                "venv",
                "build/.native",
                "docs",
                "pagermaid",
                "pagermaid_compat",
                "pyromod",
                "native",
                "languages",
                "LICENSES",
                "utils",
                "tools",
                "tests",
                "data",
                "plugins",
                "plugins_disabled",
                "work",
            )
        )
    ):
        raise RuntimeError("The deployment directory overlaps the PagerMaid sources.")
    _check_source(root)
    return root


def _protect_worktree(
    root: Path, revision: str, force: bool, output: Path | None
) -> None:
    # A reset can also delete ignored and untracked paths that obstruct checkout.
    # A fast-forward or reset must never claim a running instance's state.
    revisions = [revision] if force else ["HEAD", revision]
    changed = _git(
        root, "diff", "--no-ext-diff", "--no-renames", "-z", "--name-only", *revisions
    )
    relative_output = (
        output.relative_to(root) if output and output.is_relative_to(root) else None
    )
    state_dirs = {
        "build",
        "data",
        "plugins",
        "plugins_disabled",
        "venv",
        ".venv",
        "work",
    }
    state_names = {
        "config.yml",
        "config.env",
        ".env",
        "qrcode.png",
        "install.lock",
        "requirements2.txt",
        "docker-compose.yml",
        "docker-compose.override.yml",
        "docker-compose.storage.yml",
        "dump.rdb",
        _MANIFEST,
        ".pagermaid-build.lock",
    }
    tracked = set(_git(root, "ls-files", "-z").split("\0"))
    for name in filter(None, changed.split("\0")):
        path = Path(name)
        if relative_output and (
            path.is_relative_to(relative_output) or relative_output.is_relative_to(path)
        ):
            raise RuntimeError(
                "Git would change the build output. Use a separate source checkout."
            )
        root_state = len(path.parts) == 1 and (
            name in state_names
            or name.startswith(
                (".pagermaid-recovery.", ".pagermaid-restore-", ".pagermaid-stage-")
            )
            or ".session" in name
            or ".sqlite" in name
            or path.match("pagermaid*.tar.gz")
        )
        if root_state or path.parts[0] in state_dirs or name == "languages/custom.yml":
            raise RuntimeError(f"Git would change PagerMaid instance state: {name}")

        # A tracked directory can turn into a file, or a local-only file can
        # obstruct the checkout of a newly tracked child path.
        target = root / name
        if target.is_dir() and not target.is_symlink():
            untracked = _git(
                root, "--literal-pathspecs", "ls-files", "--others", "-z", "--", name
            )
            if untracked:
                raise RuntimeError(f"Git would replace untracked content in {name}")
        while target != root:
            if target.is_symlink() or target.is_file():
                relative = target.relative_to(root).as_posix()
                if relative not in tracked:
                    raise RuntimeError(
                        f"Git would replace an untracked file: {relative}"
                    )
                break
            target = target.parent


def _update_checkout(root: Path, force: bool, output: Path | None) -> None:
    if Path(_git(root, "rev-parse", "--show-toplevel")).resolve() != root:
        raise RuntimeError(
            "The Git worktree does not match the PagerMaid project root."
        )
    _git(root, "ls-files", "--error-unmatch", "--", *_SOURCE_MARKERS)
    branch = _git(root, "branch", "--show-current")
    remote = (
        _git(
            root,
            "for-each-ref",
            "--format=%(upstream:remotename)",
            f"refs/heads/{branch}",
        )
        if branch
        else ""
    )
    if not remote:
        if output is not None:
            return  # A deliberately pinned checkout can still supply a managed release.
        raise RuntimeError(
            "This PagerMaid checkout needs a branch with a configured upstream."
        )
    _git(root, "fetch", "--", remote)
    revision = _git(root, "rev-parse", "--verify", "@{upstream}^{commit}")
    tree = _git(root, "ls-tree", "-r", revision, "--", *_UPSTREAM_MARKERS)
    regular_files = {
        entry.partition("\t")[2]
        for entry in tree.splitlines()
        if entry.startswith(("100644 blob ", "100755 blob "))
    }
    if regular_files != set(_UPSTREAM_MARKERS):
        raise RuntimeError(
            "The configured upstream does not contain the unified PagerMaid sources."
        )
    _protect_worktree(root, revision, force, output)
    if force:
        _git(root, "reset", "--hard", revision)
    else:
        _git(root, "merge", "--ff-only", "--no-overwrite-ignore", revision)


def _apply_update(release: Path, force: bool) -> None:
    # Hold the lock in the worker even if a requesting Web/chat handler is cancelled.
    with _UPDATE_LOCK:
        root = _source(release)
        output = None if release == root else release
        if (root / ".git").exists():
            _update_checkout(root, force, output)

        command = [sys.executable, str(root / "build.py")]
        if output is None:
            command.append("--native-only")
        else:
            command.extend(["--output", str(output)])
            if force:
                command.append("--force")
        subprocess.run(command, cwd=root, check=True)
        subprocess.run(
            package_install_command(
                ["--upgrade", "-r", "requirements.txt"], sys.executable
            ),
            cwd=release,
            check=True,
        )


async def update(force: bool = False):
    await asyncio.to_thread(_apply_update, Path(__file__).resolve().parents[2], force)
