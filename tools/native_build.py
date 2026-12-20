"""Build the host CPython extension and single-process launcher with a C++17 driver."""

import ctypes
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import sysconfig
import tempfile
from contextlib import contextmanager
from pathlib import Path


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


RETIRED_PREFIX = ".pagermaid-retired-"
RECEIPT = ".pagermaid-native-v1"


def _mapped_image_error(target, error):
    return (
        os.name == "nt"
        and getattr(error, "winerror", None) in {5, 32, 1224}
        and (
            target.name == "pagermaid.exe"
            or (
                target.name.startswith("_pagermaid_native.") and target.suffix == ".pyd"
            )
        )
        and target.is_file()
    )


def _cleanup_retired(folder):
    # An unchanged receipt and matching bytes establish ownership. Never
    # recursively delete a retirement directory or touch unrelated contents.
    try:
        receipt = folder / RECEIPT
        if (
            folder.resolve() != folder
            or receipt.resolve() != receipt
            or not receipt.is_file()
            or receipt.stat().st_size != 64
        ):
            return
        checksum = receipt.read_text(encoding="ascii")
        if not re.fullmatch("[0-9a-f]{64}", checksum):
            return
        image = folder / (checksum + ".image")
        if image.resolve() != image or set(folder.iterdir()) - {image, receipt}:
            return
        if image.exists():
            if not image.is_file() or digest(image) != checksum:
                return
            image.unlink()
        receipt.unlink()
        folder.rmdir()
    except (OSError, UnicodeError):
        # A process may still have the old image mapped.
        pass


def cleanup_retired(parent):
    """Run with the corresponding release or native-cache writer lock held."""
    if os.name == "nt":
        for folder in parent.glob(RETIRED_PREFIX + "*"):
            _cleanup_retired(folder)


@contextmanager
def retired_image(target, parent):
    checksum = digest(target)
    folder = Path(tempfile.mkdtemp(prefix=RETIRED_PREFIX, dir=parent))
    receipt = folder / RECEIPT
    receipt.write_text(checksum, encoding="ascii")
    old = folder / (checksum + ".image")
    try:
        yield old
    except BaseException:
        if old.exists() and not target.exists():
            # ERROR_UNABLE_TO_MOVE_REPLACEMENT_2 can leave the old image only
            # under its backup name. Protect that copy until recovery succeeds.
            pending = folder / "rollback.pending"
            receipt.rename(pending)
            recovery = folder / "restore"
            shutil.copy2(old, recovery)
            os.replace(recovery, target)
            pending.rename(receipt)
        _cleanup_retired(folder)
        raise
    _cleanup_retired(folder)


def remove_generated_file(target, retirement_dir):
    try:
        target.unlink()
        return
    except OSError as error:
        if not _mapped_image_error(target, error):
            raise
    with retired_image(target, retirement_dir) as old:
        # A mapped image can be renamed on NTFS. The writer lock also covers
        # removing obsolete ABI variants and rolling back newly introduced files.
        os.rename(target, old)


def replace_generated_file(source, target, retirement_dir):
    """Publish a staged file, including an executable image mapped by Windows."""
    try:
        os.replace(source, target)
        return
    except OSError as error:
        if not _mapped_image_error(target, error):
            raise

    # MoveFileEx (os.replace) cannot overwrite a mapped image. ReplaceFileW
    # exchanges the file while existing processes retain their original mapping.
    from ctypes import wintypes

    replace = ctypes.WinDLL("kernel32", use_last_error=True).ReplaceFileW
    replace.argtypes = [
        wintypes.LPCWSTR,
        wintypes.LPCWSTR,
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.LPVOID,
    ]
    replace.restype = wintypes.BOOL
    # Without an explicit backup name Windows leaves anonymous ~RF*.TMP
    # images which cannot safely be distinguished from unrelated files later.
    with retired_image(target, retirement_dir) as old:
        if not replace(str(target), str(source), str(old), 0, None, None):
            code = ctypes.get_last_error()
            raise OSError(f"Could not replace {target}: {ctypes.WinError(code)}")


@contextmanager
def build_lock(path):
    """The OS releases the lock even if the build is interrupted."""
    with path.open("a+b") as handle:
        if os.name == "nt":
            import msvcrt

            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def extension_name():
    return "_pagermaid_native" + sysconfig.get_config_var("EXT_SUFFIX")


def cache_directory(root):
    abi = sysconfig.get_platform() + "-" + sys.implementation.cache_tag
    return root / "build" / ".native" / abi


def native_headers(root):
    return sorted(p for p in (root / "native").iterdir() if p.suffix in {".h", ".hpp"})


def compiler(cxx, previous=None):
    requested = cxx or os.environ.get("CXX")
    defaults = (
        ["cl", "g++", "zig"] if os.name == "nt" else ["c++", "g++", "clang++", "zig"]
    )
    choices = [requested] if requested else defaults
    if not requested and previous and previous.is_file():
        remembered = Path(previous.read_text(encoding="utf-8").strip())
        if remembered.is_absolute():
            choices.append(str(remembered))
    for name in choices:
        path = shutil.which(name)
        if path:
            return Path(path).absolute()
    raise ValueError(
        "C++17 compiler unavailable. Pass --cxx PATH or set CXX (see tools/native_build.md)."
    )


def windows_dll():
    name = ctypes.create_unicode_buffer(32768)
    if not ctypes.windll.kernel32.GetModuleFileNameW(
        ctypes.c_void_p(sys.dllhandle), name, len(name)
    ):
        raise ctypes.WinError()
    return Path(name.value)


def compile_command(driver, source, output_name, *, extension, debug):
    windows = os.name == "nt"
    msvc = driver.stem.lower() in {"cl", "clang-cl"}
    zig = driver.stem.lower() == "zig"
    include_dirs = []
    if extension or windows:
        for key in ("include", "platinclude"):
            path = Path(sysconfig.get_path(key))
            if path not in include_dirs:
                include_dirs.append(path)
        if not any((p / "Python.h").is_file() for p in include_dirs):
            raise ValueError(
                f"Install development headers for {sys.executable} (missing Python.h)"
            )

    if windows:
        dll = windows_dll()
        import_lib = dll.parent / "libs" / dll.with_suffix(".lib").name
        if extension and not import_lib.is_file():
            raise ValueError(
                f"Install the CPython development libraries (missing {import_lib})"
            )
        define = f'PAGERMAID_PYTHON_DLL="{dll.name}"'
    else:
        version = sysconfig.get_config_var("VERSION")
        define = f'PAGERMAID_PYTHON_NAME="python{version}{sys.abiflags}"'

    if msvc:
        args = [driver, "/nologo", "/std:c++17", "/EHsc", "/MD", "/utf-8"]
        args += ["/Od", "/Z7"] if debug else ["/O2", "/DNDEBUG"]
        args += [f"/I{path}" for path in include_dirs]
        args += ["/LD"] if extension else ["/D" + define]
        args += [source, "/link", "/INCREMENTAL:NO", "/Brepro", f"/OUT:{output_name}"]
        args.append(f"/LIBPATH:{import_lib.parent}")
        if extension:
            args.append("/NODEFAULTLIB:python3.lib")
            args.append(import_lib)
        else:
            # Older Python.h versions contain an MSVC autolink directive.
            args.append(f"/NODEFAULTLIB:{import_lib.name}")
        if debug:
            args.extend(["/DEBUG:FULL", "/PDBALTPATH:%_PDB%"])
        return args

    args = [driver, "c++"] if zig else [driver]
    if zig and sys.platform.startswith("linux"):
        # Zig supplies libc headers and startup objects on minimal Linux hosts.
        triple = sysconfig.get_config_var("MULTIARCH")
        if triple:
            args += ["-target", triple]
    args.append("-std=c++17")
    args += ["-O0", "-g"] if debug else ["-O2", "-DNDEBUG", "-s"]
    args += [f"-I{path}" for path in include_dirs]
    if extension:
        args += ["-shared"]
        if not windows:
            args += ["-fPIC", "-fvisibility=hidden"]
        if sys.platform == "darwin":
            args += ["-undefined", "dynamic_lookup"]
    else:
        args.append("-D" + define)
        if windows:
            args.append("-municode")
    if windows and not zig:
        args += ["-static", "-Wl,--no-insert-timestamp"]
    args.append(source)
    if extension and windows:
        args.append(import_lib)
    args += ["-o", output_name]
    return args


def build_artifact(cache, command, dependencies, output_name, rebuild):
    driver = command[0]
    env = os.environ.copy()
    # Zig's COFF linker honors SOURCE_DATE_EPOCH for PE headers.
    env.setdefault("SOURCE_DATE_EPOCH", "0")
    key = {
        "command": list(map(str, command)),
        "python": sys.version,
        "platform": sysconfig.get_platform(),
        "machine": platform.machine(),
        "compiler": [driver.stat().st_size, driver.stat().st_mtime_ns],
        "environment": {
            name: env.get(name)
            for name in (
                "SOURCE_DATE_EPOCH",
                "CL",
                "_CL_",
                "LINK",
                "INCLUDE",
                "LIB",
                "LIBRARY_PATH",
                "CPATH",
                "CPLUS_INCLUDE_PATH",
                "SDKROOT",
                "MACOSX_DEPLOYMENT_TARGET",
            )
        },
        "files": {str(path): digest(path) for path in dependencies},
    }
    fingerprint = hashlib.sha256(json.dumps(key, sort_keys=True).encode()).hexdigest()
    folder = cache / fingerprint
    folder.mkdir(exist_ok=True)
    binary = folder / output_name
    checksum = folder / "sha256"
    if (
        not rebuild
        and binary.is_file()
        and checksum.is_file()
        and checksum.read_text(encoding="ascii") == digest(binary)
    ):
        return binary
    with tempfile.TemporaryDirectory(prefix="compile-", dir=cache) as temp:
        scratch = Path(temp)
        subprocess.run(command, cwd=scratch, env=env, check=True)
        if any(digest(path) != key["files"][str(path)] for path in dependencies):
            raise ValueError(
                "Native inputs changed during compilation. Retry the build."
            )
        candidate = scratch / output_name
        value = digest(candidate)
        os.replace(candidate, binary)
        pdb = candidate.with_suffix(".pdb")
        if pdb.exists():
            os.replace(pdb, folder / pdb.name)
        (scratch / "sha256").write_text(value, encoding="ascii")
        os.replace(scratch / "sha256", checksum)
    return binary


def build_native(root, *, cxx=None, extension_only=False, debug=False, rebuild=False):
    if sys.implementation.name != "cpython" or sys.version_info < (3, 10):
        raise ValueError("Build PagerMaid with the deployment's CPython 3.10 or newer")
    native = root / "native"
    router = native / "router.cpp"
    windows = os.name == "nt"
    launcher = native / ("launcher_windows.cpp" if windows else "launcher_posix.cpp")
    ext = Path(extension_name())
    targets = [(ext, router)]
    if not extension_only:
        targets.append(
            (Path("bin") / ("pagermaid.exe" if windows else "pagermaid"), launcher)
        )
    cache = cache_directory(root)
    cache.mkdir(parents=True, exist_ok=True)
    result = {}
    with build_lock(cache / "build.lock"):
        cleanup_retired(cache)
        previous_driver = cache / "compiler.txt"
        driver = compiler(cxx, previous_driver)
        for relative, source in targets:
            extension = relative == ext
            deps = [source, Path(__file__).resolve()]
            if extension:
                deps.extend(native_headers(root))
            args = compile_command(
                driver, source, relative.name, extension=extension, debug=debug
            )
            binary = build_artifact(cache, args, deps, relative.name, rebuild)
            result[relative] = binary
        # Publish only a complete, host-tagged module into the editable source tree.
        workspace = root / ext
        if workspace.is_symlink():
            raise ValueError(f"Unexpected link at workspace extension: {workspace}")
        if not workspace.is_file() or digest(workspace) != digest(result[ext]):
            with tempfile.NamedTemporaryFile(
                dir=root, prefix=".pagermaid-native-", delete=False
            ) as f:
                temp = Path(f.name)
            try:
                shutil.copy2(result[ext], temp)
                replace_generated_file(temp, workspace, cache)
            finally:
                temp.unlink(missing_ok=True)
        if not previous_driver.exists() or previous_driver.read_text(
            encoding="utf-8"
        ) != str(driver):
            previous_driver.write_text(str(driver), encoding="utf-8")
    return result
