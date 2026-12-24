#!/usr/bin/env bash
# Standalone bootstrap for a new installation; keep stdin for the interactive wizard.
set -euo pipefail
umask 077

repository=zkysimon/RustMaid
fetch() {
    curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 --connect-timeout 15 -o "$2" "$1"
}

need() {
    local tool
    for tool in "$@"; do
        command -v "$tool" >/dev/null || { echo "缺少依赖 / Required command: $tool" >&2; exit 1; }
    done
}

docker_install() {
    local file project="$work/project"
    mkdir -p "$project/utils"
    # Only the runtime templates and menu are needed for an image installation.
    for file in utils/install-common.sh utils/docker.sh utils/docker-engine.sh utils/discover-pagermaid.sh docker-compose.gen.yml; do
        fetch "https://raw.githubusercontent.com/$repository/main/$file" "$project/$file"
    done
    bash -n "$project/utils/docker.sh"
    source "$project/utils/install-common.sh"
    source "$project/utils/docker-engine.sh"
    ensure_docker install
    local destination
    destination=$(choose_instance_directory)
    cp -R -- "$project/." "$destination/"
    mkdir -m 700 "$destination/instance"
    printf 'RUSTMAID_UID=%s\nRUSTMAID_GID=%s\n' "$(id -u)" "$(id -g)" >"$destination/.env"
    printf '管理命令 / Manage: bash %q\n' "$destination/utils/docker.sh"
    # Do not import another project's Compose file or instance mount.
    unset COMPOSE_FILE COMPOSE_ENV_FILES RUSTMAID_INSTANCE_DIR PAGERMAID_INSTANCE_DIR
    unset RUSTMAID_DOCKERFILE RUSTMAID_SOURCE_DIR RUSTMAID_IMAGE_TARGET
    unset PAGERMAID_DOCKERFILE PAGERMAID_SOURCE_DIR PAGERMAID_IMAGE_TARGET
    rm -rf -- "$work"
    trap - EXIT
    exec bash "$destination/utils/docker.sh" install
}

usable_python() {
    command -v "$1" >/dev/null || return 1
    "$1" -I -B -c 'import ctypes, ensurepip, sys, sysconfig, venv
from pathlib import Path
if sys.implementation.cache_tag != "cpython-310" or sysconfig.get_config_var("SOABI") != "cpython-310-" + sys.argv[1] + "-linux-gnu":
    sys.exit(1)
library = Path(sys.base_prefix, "lib", "libpython3.10.so.1.0")
ctypes.CDLL(str(library) if library.is_file() else library.name)
' "$2"
}

# Match the ABI of the packaged worker. Pin the same install-only artifacts
# and SHA-256 values as uv's python-build-standalone metadata.
prepare_python() {
    local cpu=$1 candidate digest
    for candidate in "${RUSTMAID_PYTHON:-}" python3.10 python3; do
        if [[ -n $candidate ]] && usable_python "$candidate" "$cpu" 2>/dev/null; then
            python=$candidate
            return
        fi
    done
    case $cpu in
        x86_64) digest=caa66b308e10f35b8114054df7d927903f971f631cfa3237b84c40d5d5f35549 ;;
        aarch64) digest=ecbe978a7ecbeb3a9aed67bb5d161180701513b4fa8101037b2a3f1ac11e96be ;;
    esac
    echo "未找到兼容的 Python 环境，正在下载独立 CPython 3.10.22 ($cpu)…"
    fetch "https://github.com/astral-sh/python-build-standalone/releases/download/20261009/cpython-3.10.22%2B20261009-$cpu-unknown-linux-gnu-install_only_stripped.tar.gz" "$work/python.tar.gz"
    (
        cd "$work"
        printf '%s  python.tar.gz\n' "$digest" | sha256sum --check --strict - || exit 1
        tar -xzf python.tar.gz --no-same-owner
    )
    python="$work/python/bin/python3.10"
    usable_python "$python" "$cpu" || { echo '下载的 CPython 无法在此主机运行。' >&2; return 1; }
}

binary_install() {
    need tar sha256sum awk
    local arch cpu python archive tag url destination
    case $(uname -m) in
        x86_64|amd64) arch=amd64; cpu=x86_64 ;;
        aarch64|arm64) arch=arm64; cpu=aarch64 ;;
        *) echo '仅支持 Linux amd64 / arm64。' >&2; exit 1 ;;
    esac
    getconf GNU_LIBC_VERSION >/dev/null 2>&1 || { echo '需要 glibc，请改用 Docker 安装。' >&2; exit 1; }
    prepare_python "$cpu"
    archive=rustmaid-linux-$arch.tar.gz
    tag=${RUSTMAID_VERSION:-}
    if [[ -z $tag ]]; then
        # Pre-releases are not returned by GitHub's /releases/latest endpoint.
        fetch "https://api.github.com/repos/$repository/releases?per_page=30" "$work/releases.json"
        tag=$("$python" -I - "$work/releases.json" "$archive" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as f:
    releases = json.load(f)
for release in releases:
    if not release["draft"] and {sys.argv[2], "SHA256SUMS"} <= {a["name"] for a in release["assets"]}:
        print(release["tag_name"])
        break
else:
    sys.exit("No complete RustMaid release for this architecture.")
PY
)
    fi
    [[ $tag =~ ^[a-zA-Z0-9][a-zA-Z0-9._+-]*$ ]] || { echo '无效的发行版本。' >&2; exit 1; }
    url="https://github.com/$repository/releases/download/$tag"
    printf 'RustMaid %s (%s)\n' "$tag" "$arch"
    fetch "$url/SHA256SUMS" "$work/SHA256SUMS"
    fetch "$url/$archive" "$work/$archive"
    (
        cd "$work"
        awk -v name="$archive" '$2 == name && NF == 2 { print $1 "  " name; count++ } END { if (count != 1) exit 1 }' SHA256SUMS |
            sha256sum --check --strict -
        mkdir release
        tar -xzf "$archive" -C release --no-same-owner
    )
    local program=$work/release
    [[ -x $program/bin/rustmaid && -x $program/bin/pagermaid-legacy-host && -f $program/legacy/requirements.txt ]] ||
        { echo '发行包不完整。' >&2; exit 1; }
    "$program/bin/rustmaid" init --help | grep -q -- '--migrate-from' ||
        { echo '此发行版本不含交互式迁移向导。请使用已发布新版或 Docker 镜像。' >&2; exit 1; }
    source "$program/utils/install-common.sh"
    destination=$(choose_instance_directory)
    cp -R -- "$program" "$destination/release"
    # Create the venv from its permanent interpreter, never from the temporary path.
    if [[ $python == "$work/python/bin/python3.10" ]]; then
        cp -a -- "$work/python" "$destination/python"
        python="$destination/python/bin/python3.10"
    fi
    "$python" -I -m venv "$destination/venv"
    local pip_python="$destination/venv/bin/python"
    "$pip_python" -I -m pip install --disable-pip-version-check --no-input --no-index --no-compile \
        --only-binary=:all: --require-hashes --find-links "$destination/release/legacy/wheels" \
        -r "$destination/release/legacy/requirements.txt"
    "$pip_python" -I -m pip check
    cat >"$destination/start.sh" <<'START'
#!/usr/bin/env bash
set -euo pipefail
umask 077
base=$(cd -- "$(dirname -- "$0")" && pwd -P)
export VIRTUAL_ENV="$base/venv"
PYTHONHOME=$("$VIRTUAL_ENV/bin/python" -I -c 'import sys; print(sys.base_prefix)')
export PYTHONHOME
export LD_LIBRARY_PATH="$PYTHONHOME/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export PATH="$VIRTUAL_ENV/bin:$PATH"
exec "$base/release/bin/rustmaid" --root "$base/instance" "$@"
START
    chmod 700 "$destination/start.sh"
    printf '启动命令 / Start: %q\n' "$destination/start.sh"
    rm -rf -- "$work"
    trap - EXIT
    exec "$destination/start.sh" run
}

main() {
    [[ $(uname -s) == Linux ]] || { echo '请在 Linux 或 WSL 2 终端中执行。' >&2; exit 1; }
    [[ -t 0 && -t 1 ]] || { echo '需要交互式终端。自动部署请使用 init --non-interactive。' >&2; exit 1; }
    need curl realpath mktemp
    work=$(mktemp -d)
    trap 'rm -rf -- "$work"' EXIT
    case ${1:-} in
        docker) docker_install ;;
        binary) binary_install ;;
        *) echo 'Usage: bash quick-install.sh binary|docker' >&2; exit 2 ;;
    esac
}
main "$@"
