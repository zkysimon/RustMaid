# Building PagerMaid

Build on the destination operating system and CPU architecture with the CPython
minor version that will run the application. CPython 3.10+ development headers
and a C++17 toolchain are needed at build time. On Windows x64 use the python.org
installation with its development libraries. Run MSVC from an x64 Developer
Command Prompt or use MinGW-w64 g++ or Zig. Linux can use g++, clang++ or Zig.

## External libraries

The C++ sources use the CPython C API, the C++ standard library and host operating
system APIs. Windows builds link the extension through the import library supplied
by CPython. POSIX extensions resolve CPython symbols in the running interpreter.
MSVC builds use the matching x64 Visual C++ runtime. Linux system-compiler builds
need a compatible C++ runtime on the destination. The pinned Zig toolchain links
its C++ runtime into the native artifacts. Python package pins for the application
and its two Telegram SDKs are in [requirements.txt](../requirements.txt).

## Editable source

From the source root, use your application's Python environment for these commands.
The requirements file pins TeamPGM's Pyrogram and Telethon along with the libraries
for Web access, plugin scheduling, storage and the other application features.
Pip uses Git to install the SDK references. Plugins that use Redis can also
install the client in `requirements-legacy-redis.txt`.

```sh
python -m pip install -r requirements.txt
python build.py --native-only
python -m pagermaid
```

The build writes `_pagermaid_native` with that interpreter's extension suffix
beside the Python packages. Edit Python code in place. Rerun the native build
after editing C++ files. For an unoptimized extension with debug symbols, use
`python build.py --native-only --debug`. MSVC's PDB stays in `build/.native/`.

## Deployable directory

```sh
python build.py
```

Copy the resulting `build/PagerMaid/` directory as a unit. It contains the native
launcher, host extension, Python source, resources, build inputs and requirements.
On the target, create or activate a matching venv, install `requirements.txt`,
then run `bin/pagermaid` on POSIX or `bin\pagermaid.exe` on Windows.
The following commands use a release-local Linux venv.

```sh
cd build/PagerMaid
python3 -m venv .venv
.venv/bin/python -m pip install -r requirements.txt
bin/pagermaid
```

These PowerShell commands use Python 3.13 for a Windows release built with 3.13.

```powershell
Set-Location build\PagerMaid
py -3.13 -m venv .venv
.\.venv\Scripts\python.exe -m pip install -r requirements.txt
.\bin\pagermaid.exe
```

The launcher changes to its release root and passes all application arguments to
`python -m pagermaid`. It selects the interpreter in the following order.

1. The executable path in `PAGERMAID_PYTHON`.
2. The venv named by `VIRTUAL_ENV`.
3. The release's `.venv` or `venv`.
4. A matching `python3.X` on POSIX or `python.exe` on the Windows `PATH`.

POSIX replaces the launcher process with the interpreter. Windows loads the matching
Python DLL in-process and sets CPython's executable to the selected interpreter.
The environment, venv site-packages, process ID and application exit code are
preserved. Direct `python -m pagermaid` works from the release root as well.
On first startup the application creates `data/config.yml` and exits for setup.

Use `python build.py --output /path/to/instance` to update an existing instance.
The manifest tracks generated files. Unchanged files retain their timestamps.
Local edits to tracked files stop an update unless you pass `--force`. Instance
configuration, sessions, databases, plugins, venvs and unrelated files are
outside the release manifest.

On Windows NTFS, an in-place update can replace the running launcher and loaded
extension. The current process keeps its original mapped images. A restart
loads the updated pair. Windows retains each mapped image in a private
`.pagermaid-retired-*` directory with an ownership receipt. A subsequent build
removes unchanged retired images after their processes exit. Other filesystems
or sharing modes can refuse replacement. In that case stop the instance and
rerun the build.

Native outputs are cached by interpreter, platform, compiler, flags, source and
header content under `build/.native/`. The full build reuses an optimized
extension produced by `--native-only`. Use `--rebuild` to invoke the compiler
again. A previously selected compiler is remembered in the local build cache.
Build into separate output directories to keep several host/ABI variants.

## Optional portable compiler

Pass an executable path with `--cxx`, or set `CXX` before building. The Zig
driver is named `zig` or `zig.exe`. The builder adds its `c++` subcommand.
These PowerShell commands place the pinned toolchain and its compilation cache
in a temporary directory.

```powershell
$toolDir = Join-Path $env:TEMP "pagermaid-zig-0.13.0"
python -m pip install --no-cache-dir --no-deps --target $toolDir ziglang==0.13.0
$env:CXX = Join-Path $toolDir "ziglang\zig.exe"
$env:ZIG_GLOBAL_CACHE_DIR = Join-Path $toolDir "cache"
python build.py
```

The Linux equivalent uses a new temporary directory.

```sh
tool_dir="$(mktemp -d)"
python -m pip install --no-cache-dir --no-deps --target "$tool_dir" ziglang==0.13.0
export CXX="$tool_dir/ziglang/zig"
export ZIG_GLOBAL_CACHE_DIR="$tool_dir/cache"
python build.py
```

The compiler and its cache stay on the build host. An installed release uses its
local CPython runtime and installed dependencies.
