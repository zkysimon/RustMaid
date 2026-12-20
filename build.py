"""Build one host-native PagerMaid deployment from the editable source tree."""

import argparse
import json
import os
import re
import shutil
import stat
import subprocess
import tempfile
from pathlib import Path

from tools.native_build import (
    build_lock,
    build_native,
    cleanup_retired,
    digest,
    extension_name,
    native_headers,
    remove_generated_file,
    replace_generated_file,
)

ROOT = Path(__file__).resolve().parent
MANIFEST = ".pagermaid-build.json"
LOCK = ".pagermaid-build.lock"
PACKAGES = {"pagermaid", "pyromod", "pagermaid_compat"}

# Only these deployment inputs, Python packages and resource types are published.
REQUIRED = {
    "README.md",
    "NOTICE.md",
    "LICENSE",
    "LICENSES/PagerMaid-Pyro.txt",
    "LICENSES/PagerMaid-Modify.txt",
    "build.py",
    "config.gen.yml",
    "requirements.txt",
    "requirements-legacy-redis.txt",
    "pyproject.toml",
    "uv.lock",
    "native/router.cpp",
    "native/launcher_windows.cpp",
    "native/launcher_posix.cpp",
    "tools/__init__.py",
    "tools/native_build.py",
    "tools/native_build.md",
    "pagermaid/__main__.py",
    *(f"{name}/__init__.py" for name in PACKAGES),
}
FILES = REQUIRED | {
    "INSTALL.md",
    "EXTERNAL_LIBRARIES.md",
    ".dockerignore",
    "Dockerfile",
    "Dockerfile.alpine",
    "docker-compose.gen.yml",
    "docker-compose.update.yml",
    "languages/custom.yml.example",
    "pagermaid/_legacy_emoji.txt",
    "pagermaid/assets/config.gen.yml",
    "pagermaid/assets/gm_model.conf",
    "pagermaid/assets/gm_policy.csv",
    "pagermaid/assets/logo.jpg",
    "pagermaid/assets/pagermaid",
    "utils/configure.sh",
    "utils/docker-config.sh",
    "utils/docker.md",
    "utils/docker.sh",
    "utils/gensession.py",
    "utils/install-common.sh",
    "utils/install.sh",
    "utils/run",
    "utils/pagermaid",
}
RESOURCE_TYPES = {
    "native": {".h", ".hpp"},
    "docs": {".md"},
    "LICENSES": {".md", ".txt"},
    "languages/built-in": {".yml"},
    "pagermaid/web/html": {".html"},
}
INSTANCE_DIRS = {
    "data",
    "plugins",
    "plugins_disabled",
    "work",
    "venv",
    "site-packages",
    "__pycache__",
    "build",
    "dist",
    "tests",
}


def checked_path(root, relative):
    path = root / relative
    if relative.anchor or ".." in relative.parts or path.resolve() != path:
        raise ValueError(f"Unsafe release path: {relative}")
    return path


def allowed_file(relative):
    name = relative.as_posix()
    if name in FILES:
        return True
    if relative.name.startswith("."):
        return False
    if relative.suffix in RESOURCE_TYPES.get(relative.parent.as_posix(), ()):
        return True
    if name in {"bin/pagermaid", "bin/pagermaid.exe"}:
        return True
    if len(relative.parts) == 1:
        return (
            re.fullmatch(r"_pagermaid_native\.[\w-]+(?:\.[\w-]+)*\.(so|pyd)", name)
            is not None
        )
    return (
        relative.parts[0] in PACKAGES
        and relative.suffix == ".py"
        and relative.stem.isidentifier()
        and all(
            p.isidentifier() and p not in INSTANCE_DIRS for p in relative.parts[:-1]
        )
    )


def collect_sources(root):
    sources = {}

    def add(path):
        relative = path.relative_to(root)
        if allowed_file(relative):
            checked_path(root, relative)
            if path.is_file():
                sources[relative] = path

    for name in FILES:
        add(root / name)
    for name, suffixes in RESOURCE_TYPES.items():
        folder = checked_path(root, Path(name))
        if folder.is_dir():
            for path in folder.iterdir():
                if path.suffix in suffixes:
                    add(path)
    for package in PACKAGES:
        directories = [checked_path(root, Path(package))]
        while directories:
            directory = directories.pop()
            for path in directory.iterdir():
                if path.suffix == ".py":
                    add(path)
                elif (
                    path.name.isidentifier()
                    and path.name not in INSTANCE_DIRS
                    and path.is_dir()
                ):
                    checked_path(root, path.relative_to(root))
                    if (path / "pyvenv.cfg").exists():
                        continue
                    # common is an intentional namespace package.
                    if (
                        path / "__init__.py"
                    ).is_file() or path == root / "pagermaid/common":
                        directories.append(path)
    missing = sorted(REQUIRED - {p.as_posix() for p in sources})
    if missing:
        raise ValueError(f"Missing deployment inputs: {', '.join(missing)}")
    return sources


def read_manifest(output):
    manifest = checked_path(output, Path(MANIFEST))
    if not manifest.exists():
        return {}
    data = json.loads(manifest.read_text(encoding="utf-8"))
    if (
        not isinstance(data, dict)
        or data.get("format") != 2
        or data.get("product") != "PagerMaid"
    ):
        raise ValueError(f"{output} contains a different release")
    if not isinstance(data.get("files"), dict) or not data["files"]:
        raise ValueError(f"Invalid release manifest: {manifest}")
    files = {}
    for name, checksum in data["files"].items():
        relative = Path(name)
        if (
            not relative.parts
            or relative.as_posix() != name
            or "\\" in name
            or ":" in name
            or not allowed_file(relative)
            or not isinstance(checksum, str)
            or not re.fullmatch("[0-9a-f]{64}", checksum)
        ):
            raise ValueError(f"Invalid release manifest entry: {name!r}")
        checked_path(output, relative)
        files[relative] = checksum
    return files


def publish(output, stage, changed, stale):
    backups = stage / "previous"
    affected = [*changed, *stale, Path(MANIFEST)]
    for relative in affected:
        target = output / relative
        if target.exists():
            backup = backups / relative
            backup.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(target, backup)

    installed = []
    try:
        for relative in affected:
            target = output / relative
            candidate = stage / "next" / relative
            if candidate.exists():
                target.parent.mkdir(parents=True, exist_ok=True)
                replace_generated_file(candidate, target, output)
            else:
                remove_generated_file(target, output)
            installed.append(relative)
    except BaseException:
        for relative in reversed(installed):
            backup = backups / relative
            target = output / relative
            if backup.exists():
                replace_generated_file(backup, target, output)
            else:
                remove_generated_file(target, output)
        raise


def executable(relative):
    return relative.suffix == ".sh" or relative.as_posix() in {
        "bin/pagermaid",
        "utils/run",
        "utils/pagermaid",
        "pagermaid/assets/pagermaid",
    }


def build(output=None, root=ROOT, *, force=False, cxx=None, rebuild=False):
    root = Path(root).resolve()
    output = Path(output or root / "build/PagerMaid").resolve()
    protected = (
        PACKAGES
        | set(RESOURCE_TYPES)
        | INSTANCE_DIRS
        | {"tools", "utils", "languages", ".git", ".venv"}
    )
    protected.discard("build")
    if (
        root.is_relative_to(output)
        or output == root / "build"
        or output.is_relative_to(root / "build/.native")
        or any(output.is_relative_to(root / name) for name in protected)
    ):
        raise ValueError(
            "Choose a deployment directory outside the source packages and build cache"
        )
    sources = collect_sources(root)
    output.mkdir(parents=True, exist_ok=True)
    with build_lock(checked_path(output, Path(LOCK))):
        previous = read_manifest(output)
        cleanup_retired(output)
        hashes = {relative: digest(source) for relative, source in sources.items()}
        artifacts = build_native(root, cxx=cxx, rebuild=rebuild)
        if any(path.relative_to(root) not in sources for path in native_headers(root)):
            raise ValueError("Native headers changed during build. Retry the build.")
        for relative, source in sources.items():
            if relative.parts[0] == "native" and digest(source) != hashes[relative]:
                raise ValueError(f"Native source changed during build: {relative}")
        sources.update(artifacts)
        hashes.update({relative: digest(path) for relative, path in artifacts.items()})
        changed, stale = [], []
        for relative in sorted(previous.keys() | hashes.keys()):
            target = checked_path(output, relative)
            current = digest(target) if target.exists() else None
            if current == hashes.get(relative):
                if (
                    current
                    and os.name != "nt"
                    and executable(relative)
                    and not target.stat().st_mode & stat.S_IXUSR
                ):
                    changed.append(relative)
                continue
            if (
                current is not None
                and current != previous.get(relative)
                and not (force and relative in previous)
            ):
                raise ValueError(
                    f"Local file differs from the generated release: {target}"
                )
            (changed if relative in sources else stale).append(relative)

        if changed or stale or previous != hashes or not (output / MANIFEST).exists():
            with tempfile.TemporaryDirectory(
                prefix=".pagermaid-stage-", dir=output
            ) as temp:
                stage = Path(temp)
                files = stage / "next"
                files.mkdir()
                for relative in changed:
                    destination = files / relative
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(sources[relative], destination)
                    destination.chmod(0o755 if executable(relative) else 0o644)
                    if digest(destination) != hashes[relative]:
                        raise ValueError(f"Source changed during build: {relative}")
                state = {
                    "format": 2,
                    "product": "PagerMaid",
                    "files": {p.as_posix(): value for p, value in hashes.items()},
                }
                (files / MANIFEST).write_text(
                    json.dumps(state, sort_keys=True, indent=2) + "\n",
                    encoding="utf-8",
                    newline="\n",
                )
                publish(output, stage, changed, stale)
    return len(sources), len(changed), len(stale)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output", type=Path, help="Deployment directory (default: build/PagerMaid)"
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="Replace local edits to manifest-owned files",
    )
    parser.add_argument(
        "--cxx",
        help="C++ compiler executable, e.g. cl, g++ or /path/to/zig (default: CXX or PATH)",
    )
    parser.add_argument(
        "--native-only",
        action="store_true",
        help="Build only the workspace CPython extension",
    )
    parser.add_argument(
        "--debug",
        action="store_true",
        help="Use an unoptimized extension with --native-only",
    )
    parser.add_argument(
        "--rebuild",
        action="store_true",
        help="Recompile even when native inputs match the cache",
    )
    args = parser.parse_args()
    if args.native_only and (args.output or args.force):
        parser.error("--output and --force apply to full builds")
    if args.debug and not args.native_only:
        parser.error("--debug requires --native-only")
    try:
        if args.native_only:
            build_native(
                ROOT,
                cxx=args.cxx,
                extension_only=True,
                debug=args.debug,
                rebuild=args.rebuild,
            )
            print(ROOT / extension_name())
        else:
            output = args.output or ROOT / "build/PagerMaid"
            total, changed, stale = build(
                output, force=args.force, cxx=args.cxx, rebuild=args.rebuild
            )
            print(
                f"{output.resolve()} ({total} files, {changed} written, {stale} removed)"
            )
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Build failed: {error}\n")


if __name__ == "__main__":
    main()
