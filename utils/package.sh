#!/usr/bin/env bash
# Build a host-native archive. Only explicitly staged files reach the tarball.
set -euo pipefail
umask 022
if [[ $# -lt 2 || $# -gt 3 || ( $1 != core && $1 != legacy ) ]]; then
    echo "Usage: bash utils/package.sh core|legacy NEW_ARCHIVE.tar.gz [VERIFIED_NATIVE_BINARY]" >&2
    exit 2
fi
flavor=$1
prebuilt=
if [[ $# == 3 ]]; then
    [[ -f $3 && -x $3 ]] || { echo "Expected a verified native executable: $3" >&2; exit 1; }
    prebuilt=$(cd -- "$(dirname -- "$3")" && pwd -P)/$(basename -- "$3")
fi
output_dir=$(cd -- "$(dirname -- "$2")" && pwd -P)
output=$output_dir/$(basename -- "$2")
if [[ -e $output || -L $output ]]; then
    echo "Output already exists: $output" >&2
    exit 1
fi
cd -- "$(dirname -- "$0")/.."
source_dir=$(pwd -P)
# Build on the native temporary filesystem (including when WSL publishes to
# a Windows drive). The final temporary archive resides beside its destination.
work=$(mktemp -d "${TMPDIR:-/tmp}/rustmaid-package.XXXXXXXX")
pending=
cleanup() {
    rm -rf -- "$work"
    if [[ -n $pending ]]; then rm -f -- "$pending"; fi
}
trap cleanup EXIT
stage=$work/package
mkdir -p "$stage/bin"
host=$(rustc -vV | sed -n 's/^host: //p' | tr -d '\r')
[[ -n $host ]]
suffix=
[[ $host != *-windows-* ]] || suffix=.exe
# Use Cargo's normal native release cache. Override an explicit cross-target
# environment for the host programs that this packager executes locally.
native_target=()
if [[ -n ${CARGO_BUILD_TARGET:-} && $CARGO_BUILD_TARGET != "$host" ]]; then native_target=(--target "$host"); fi
command -v jq >/dev/null || { echo 'jq is required on the build machine.' >&2; exit 1; }
if [[ $host == *-windows-msvc ]]; then
    # Git Bash prepends its coreutils link.exe even in a VS Developer shell.
    # cl.exe and Microsoft's linker live in the same toolset directory.
    cl=$(command -v cl.exe || true)
    if [[ -n $cl ]]; then
        toolset=$(dirname -- "$cl")
        if [[ -x $toolset/link.exe ]]; then export PATH="$toolset:$PATH"; fi
    fi
fi

# Cargo reports the real output paths even with a custom target directory.
artifact() {
    local path
    path=$(jq -ers --arg name "$2" '
        [.[] | select(.reason == "compiler-artifact" and .target.name == $name)
         | .executable // (.filenames[] | select(endswith(".wasm")))]
        | unique | select(length == 1) | .[0]' "$1" | tr -d '\r')
    if command -v cygpath >/dev/null; then cygpath -u "$path"; else printf '%s\n' "$path"; fi
}

build() {
    local report=$1
    shift
    cargo build --locked --release --message-format=json-render-diagnostics "$@" >"$report"
}

stage_native() {
    local name=$1 source version
    if [[ -z $prebuilt ]]; then
        build "$work/$name.jsonl" --package "$name" --bin "$name" "${native_target[@]}"
        source=$(artifact "$work/$name.jsonl" "$name")
    else
        # A CI-verified binary may be promoted without recompilation. Its
        # archived notices come from the matching locked normal/build graph.
        cargo tree --locked --target "$host" -p "$name" --edges normal,build --prefix none --format '{p}' |
            awk '$2 ~ /^v[0-9]/ {print $1 "@" substr($2, 2)}' | tr -d '\r' | sort -u >"$work/selected-crates"
        cargo metadata --locked --format-version 1 --filter-platform "$host" >"$work/metadata.json"
        jq -er --rawfile selected "$work/selected-crates" '
            ($selected | split("\n") | map(select(length > 0))) as $ids |
            [$ids[] as $id | .packages[] | select((.name + "@" + .version) == $id)] as $crates |
            if ($crates | map(.name + "@" + .version) | unique | length) != ($ids | length)
            then error("missing locked crate metadata") else
                $crates[] | "\(.id)\t\(.manifest_path)" end' "$work/metadata.json" >"$work/native-notices"
        version=$(jq -er --arg name "$name" '.packages[] | select(.source == null and .name == $name) | .version' "$work/metadata.json" | tr -d '\r')
        version=${RUSTMAID_RELEASE_VERSION:-$version}
        [[ $("$prebuilt" --version | tr -d '\r') == "$name $version" ]] || {
            echo "$prebuilt does not report $name $version" >&2; exit 1;
        }
        source=$prebuilt
    fi
    cp -- "$source" "$stage/bin/$name$suffix"
}

if [[ $flavor == core ]]; then
    program=rustmaid
    stage_native "$program"
    build "$work/ping.jsonl" --package pagermaid-example-ping --lib --target wasm32-unknown-unknown
    mkdir -p "$stage/examples/ping" "$stage/utils"
    cp -- examples/ping/plugin.toml "$stage/examples/ping/"
    build "$work/packer.out" --package pagermaid-plugin-sdk --features pack --bin pagermaid-plugin-pack "${native_target[@]}"
    "$(artifact "$work/packer.out" pagermaid-plugin-pack)" \
        "$(artifact "$work/ping.jsonl" pagermaid_example_ping)" "$stage/examples/ping/plugin.wasm"
    cp -- INSTALL.md "$stage/"
    cp -- utils/{configure,install,install-common}.sh utils/docker.md "$stage/utils/"
    # Exercise the same command before and after installing the release example.
    check_ping() {
        printf '%s\n' '{"id":7,"chat_id":23,"sender_id":1,"outgoing":true,"text":",ping"}' |
            "$stage/bin/$program$suffix" --root "$work/check" replay - >"$work/actions"
        jq -es --arg op "$1" --arg text "$2" '
            map([.type, .action.op, .action.text, .action.chat_id, .action.message_id])
            == [["action", $op, $text, 23, 7]]' "$work/actions" >/dev/null || {
            echo "Expected ,ping to produce one $1 with text '$2'." >&2
            cat "$work/actions" >&2
            exit 1
        }
    }
    "$stage/bin/$program$suffix" --root "$work/check" init
    cat >"$work/ping-rpc.ndjson" <<'EOF'
{"expect":{"op":"raw","chat_id":23,"extra":{"tl":"7He+egAAAAAAAAAA"}},"value":{"tl":"xXN3NBAAAAAAAAAAAAAAAAAAAAA="}}
{"expect":{"op":"edit","chat_id":23,"message_id":7,"text":"Pong!"}}
{"expect":{"op":"edit","chat_id":23,"message_id":7}}
EOF
    printf '%s\n' '{"id":7,"chat_id":23,"sender_id":1,"outgoing":true,"text":",ping"}' |
        "$stage/bin/$program$suffix" --root "$work/check" replay - --responses "$work/ping-rpc.ndjson" >"$work/actions"
    jq -es 'length == 3 and (.[2].action.text | test("^Pong! [|] PING: [0-9.]+ ms [|] MSG: [0-9.]+ ms$"))' "$work/actions" >/dev/null
    "$stage/bin/$program$suffix" --root "$work/check" apt install ping
    cmp -- "$stage/examples/ping/plugin.toml" "$work/check/plugins/ping/plugin.toml"
    cmp -- "$stage/examples/ping/plugin.wasm" "$work/check/plugins/ping/plugin.wasm"
    "$stage/bin/$program$suffix" --root "$work/check" apt status --json >"$work/registrations"
    jq -e 'any(.registrations[]; .dialect == "pm" and .plugin == "ping" and .command == "ping")' \
        "$work/registrations" >/dev/null || { echo 'Packaged ping did not register.' >&2; exit 1; }
    check_ping reply pong
    docs=$stage
else
    python_path=${PYO3_PYTHON:-python3}
    export PYO3_PYTHON
    PYO3_PYTHON=$("$python_path" -I -c 'import sys; print(sys.executable)' | tr -d '\r')
    python_home=$("$python_path" -I -c 'import sys; print(sys.base_prefix)' | tr -d '\r')
    if [[ $host == *-windows-* ]]; then
        python_bin_dir=$(cygpath -u "$python_home")
        export PATH="$python_bin_dir:$PATH"
    elif [[ $host == *-linux-* ]]; then
        python_lib=$("$python_path" -I -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR") or "")')
        if [[ -n $python_lib ]]; then export LD_LIBRARY_PATH="$python_lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"; fi
    fi
    docs=$stage/legacy
    program=pagermaid-legacy-host
    wheels=$docs/wheels
    mkdir -p "$wheels"
    "$python_path" -c 'import sys, sysconfig
if sys.implementation.name != "cpython" or not (3, 10) <= sys.version_info[:2] <= (3, 13) or sysconfig.get_config_var("Py_GIL_DISABLED"):
    sys.exit("Use a GIL-enabled CPython 3.10 through 3.13 with PyO3 0.24")
print(sys.implementation.cache_tag, sysconfig.get_platform())' >"$docs/PYTHON-ABI.txt"
    stage_native "$program"
    # The embedding interpreter can itself belong to a pip-less virtualenv.
    # pip wheel builds in isolation and leaves this new runtime environment clean.
    "$python_path" -I -m venv "$work/check-venv"
    check_python=$work/check-venv/bin/python
    [[ -x $check_python ]] || check_python=$work/check-venv/Scripts/python.exe
    "$check_python" -I -m pip wheel --disable-pip-version-check --no-input --no-deps \
        --wheel-dir "$wheels" -r utils/legacy-requirements.txt
    # Precompile only the pinned SDK source, as a separate deterministic wheel.
    # The original wheels and their source/RECORD remain unchanged.
    "$check_python" -I -B utils/build-sdk-bytecode.py "$wheels"
    cp -- utils/legacy-requirements.txt "$docs/sources.txt"
    cp -- utils/legacy-notices.md "$docs/SDK-NOTICES.md"
    for wheel in "$wheels"/*.whl; do
        file=${wheel##*/}
        name=${file%%-*}
        rest=${file#*-}
        digest=$(sha256sum <"$wheel")
        printf '%s==%s --hash=sha256:%s\n' "$name" "${rest%%-*}" "${digest%% *}"
    done >"$docs/requirements.txt"
    "$check_python" -I -m pip install --disable-pip-version-check --no-index --no-compile --only-binary=:all: \
        --require-hashes --find-links "$wheels" -r "$docs/requirements.txt"
    "$check_python" -I -m pip check
    "$check_python" -I -B -c 'import amis, fastapi, starlette'
    # Assert pip installed usable caches before publishing the wheelhouse.
    # The ordinary loader still checks source hashes and ABI magic at runtime.
    "$check_python" -I -B -c '
import importlib.machinery
from pathlib import Path
import sysconfig
site = Path(sysconfig.get_path("purelib"))
original = importlib.machinery.SourceFileLoader.source_to_code
def no_sdk_compile(loader, data, path, *args, **kwargs):
    if any(Path(path).is_relative_to(site / name) for name in ("pyrogram", "telethon")):
        raise RuntimeError("Bundled SDK cache not used: " + path)
    return original(loader, data, path, *args, **kwargs)
importlib.machinery.SourceFileLoader.source_to_code = no_sdk_compile
import pyrogram, telethon
'
    mkdir -p "$work/check/data" "$work/check/plugins"
    # Check the scoped compatibility modules and register both handlers at startup.
    cat >"$work/check/plugins/probe_pyro.py" <<'PYRO'
import os
import sys
from pathlib import Path

from PIL import Image, __version__ as pillow_version
from pagermaid import bot
from pyrogram import filters
from pagermaid.web.api.login import login
import pagermaid.utils.bot_utils as bot_utils

expected_version = "12.3.0" if sys.version_info < (3, 11) else "13.0.0"
if pillow_version != expected_version:
    raise RuntimeError(f"Expected Pillow {expected_version}, found {pillow_version}")
if not Path(Image.__file__).resolve().is_relative_to(Path(os.environ["VIRTUAL_ENV"]).resolve()):
    raise RuntimeError(f"PIL.Image loaded from outside the packaged venv: {Image.__file__}")
if Image.new("L", (1, 1), 42).convert("RGB").getpixel((0, 0)) != (42, 42, 42):
    raise RuntimeError("Pillow grayscale to RGB conversion failed")

if hasattr(bot_utils, "attach_report"):
    raise RuntimeError("Pyro bot_utils still exposes attach_report")

@bot.on_message(filters.command("packprobe"))
async def observe(client, message):
    pass
PYRO
    cat >"$work/check/plugins/probe_modify.py" <<'MODIFY'
from unittest.mock import patch
from pagermaid import bot
from pagermaid.utils import pip_install
from telethon import events
import pagermaid.utils.bot_utils as bot_utils

with patch("subprocess.run", side_effect=AssertionError("bundled Pillow started pip")):
    if not (pip_install("Pillow") and pip_install("pillow", alias="PIL")):
        raise RuntimeError("pip_install did not recognize the installed PIL module")

if hasattr(bot_utils, "attach_report"):
    raise RuntimeError("Modify bot_utils still exposes attach_report")

@bot.on(events.NewMessage(pattern="^packprobe$"))
async def observe(event):
    pass
MODIFY
    check_env=$("$check_python" -I -c 'import sys; print(sys.prefix)' | tr -d '\r')
    VIRTUAL_ENV="$check_env" PYTHONHOME="$python_home" PYTHONNOUSERSITE=1 PYTHONPATH='' \
        timeout 90 "$stage/bin/$program$suffix" --root "$work/check" </dev/null >"$work/worker-ready"
    jq -es 'any(.[]; .type == "ready" and ((.issues // []) | length) == 0 and
        ([.registrations[] | [.plugin, .dialect]] | sort) == [["probe_modify","modify"],["probe_pyro","pyro"]])' \
        "$work/worker-ready" >/dev/null || {
        echo 'Optional worker failed its offline SDK startup check.' >&2
        cat "$work/worker-ready" >&2
        exit 1
    }
fi

version_line=$("$stage/bin/$program$suffix" --version | tr -d '\r')
[[ $version_line == "$program "* ]]
package_version=${version_line#"$program "}
revision=
if command -v git >/dev/null && git rev-parse --is-inside-work-tree >/dev/null 2>&1 && git diff --quiet HEAD --; then
    revision=$(git rev-parse --verify HEAD)
fi
jq -n --arg repo 'zkysimon/RustMaid' --arg commit "$revision" --arg target "$host" \
    --arg version "$package_version" --arg flavor "$flavor" \
    '{schema:1,repository:$repo,commit:$commit,target:$target,version:$version,flavor:$flavor}' >"$docs/RELEASE-INFO.json"
{
    printf '%s\n' "$version_line"
    printf 'Target %s\n' "$host"
    rustc --version
    if [[ -n $prebuilt ]]; then printf 'Native executable supplied from a verified build\n'; fi
} >"$docs/BUILD-INFO.txt"
cp -- LICENSE NOTICE.md "$docs/"
mkdir -p "$docs/LICENSES"
cp -- LICENSES/PagerMaid-{Modify,Pyro}.txt "$docs/LICENSES/"
sysroot=$(rustc --print sysroot | tr -d '\r')
if command -v cygpath >/dev/null; then sysroot=$(cygpath -u "$sysroot"); fi
rust_docs=$sysroot/share/doc/rust
for notice in COPYRIGHT-library.html COPYRIGHT.html COPYRIGHT; do
    if [[ -f $rust_docs/$notice ]]; then cp -- "$rust_docs/$notice" "$docs/LICENSES/"; break; fi
done

# Include notices for the native executable and the shipped guest component.
{
    if [[ -f $work/native-notices ]]; then cat -- "$work/native-notices"; fi
    for report in "$work"/*.jsonl; do
        if [[ -f $report ]]; then
            jq -r 'select(.reason == "compiler-artifact") | "\(.package_id)\t\(.manifest_path)"' "$report"
        fi
    done
} | tr -d '\r' | LC_ALL=C sort -u >"$work/crates"
while IFS=$'\t' read -r id manifest; do
    if command -v cygpath >/dev/null; then manifest=$(cygpath -u "$manifest"); fi
    dir=$(cd -- "$(dirname -- "$manifest")" && pwd -P)
    case $dir in "$source_dir"/crates/*|"$source_dir"/examples/ping) continue ;; esac
    printf '\n%s\n' "${id##*#}"
    sed -n '/^license = /p; /^repository = /p' "$manifest"
    while IFS= read -r -d '' notice; do
        printf '\n%s\n' "${notice#"$dir/"}"
        cat -- "$notice"
    done < <(find "$dir" -type f \( -iname 'LICENSE*' -o -iname 'LICENCE*' -o -iname 'COPYING*' \
        -o -iname 'NOTICE*' -o -iname 'COPYRIGHT*' -o -iname 'THIRD-PARTY*' -o -ipath '*/licenses/*.txt' \) \
        ! -iname '*.rs' ! -iname '*.c' ! -iname '*.h' ! -iname '*.py' -print0 | LC_ALL=C sort -z)
done <"$work/crates" >"$docs/LICENSES/Rust-dependencies.txt"

# The SDK encoder publishes via a private temporary file. Make the entire
# release readable to a service account when the archive is extracted by root.
find "$stage" -type d -exec chmod 0755 {} +
find "$stage" -type f -exec chmod 0644 {} +
chmod 0755 "$stage/bin/$program$suffix"
if [[ $flavor == core ]]; then chmod 0755 "$stage/utils/"{configure,install}.sh; fi
pending=$(mktemp "$output_dir/.rustmaid-archive.XXXXXXXX")
tar --numeric-owner --owner=0 --group=0 --sort=name -czf "$pending" -C "$stage" .
chmod 0644 "$pending"
# Publish a complete archive; a competing build cannot replace an existing file.
ln -T -- "$pending" "$output"
printf 'Created %s (%s)\n' "$output" "$host"
