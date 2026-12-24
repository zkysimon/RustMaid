#!/usr/bin/env bash
# Shared by the Bash installers in a source checkout or extracted complete release.
release_dir() {
    (cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
}

enter_release() {
    cd -- "$(release_dir)" || return 1
    if [[ ! -f Cargo.toml && ! -x bin/rustmaid && ! -f docker-compose.gen.yml ]]; then
        echo "Expected a RustMaid source checkout, Compose project or binary release." >&2
        return 1
    fi
}

native_binary() {
    local candidate
    if [[ -n ${PAGERMAID_BIN:-} ]]; then
        candidate=$PAGERMAID_BIN
    elif [[ -f Cargo.toml ]]; then
        candidate=${CARGO_TARGET_DIR:-target}/release/rustmaid
    else
        candidate=bin/rustmaid
    fi
    if [[ ! -x $candidate || -d $candidate ]]; then
        echo "Missing $candidate. Unpack the complete release, run 'cargo build --locked --release -p rustmaid -p pagermaid-legacy-host' in the source checkout, or set PAGERMAID_BIN." >&2
        return 1
    fi
    printf '%s/%s\n' "$(cd -- "$(dirname -- "$candidate")" && pwd -P)" "$(basename -- "$candidate")"
}

# Only first-time interactive installers call this. Reserve the final component
# with mkdir (no -p), so even a competing installer cannot be overwritten.
choose_instance_directory() {
    local parent destination default_parent=${HOME:-/opt}
    if (( EUID == 0 )); then default_parent=/opt; fi
    printf '%s\n' '请选择安装父目录。脚本将在其中创建 rustmaid，所选目录下不能已有 rustmaid 目录、文件或符号链接。' >&2
    while true; do
        IFS= read -r -p "安装父目录 / Parent directory [$default_parent]: " parent || return 1
        parent=${parent:-$default_parent}
        case $parent in
            '~') parent=$HOME ;;
            '~/'*) parent=$HOME/${parent:2} ;;
        esac
        if [[ $parent != /* || $parent == *[[:cntrl:]]* || $parent == *:* ]]; then
            echo "请使用绝对路径，例如 /opt 或 /srv/apps。" >&2
            continue
        fi
        if ! (umask 022; mkdir -p -- "$parent") || ! parent=$(realpath -e -- "$parent"); then
            echo "无法创建或访问该父目录，请重新选择。" >&2
            continue
        fi
        destination=${parent%/}/rustmaid
        if [[ $destination == *[[:cntrl:]]* || $destination == *:* ]]; then
            echo "该路径无法作为安装目录，请重新选择。" >&2
            continue
        fi
        if [[ -e $destination || -L $destination ]]; then
            printf '已存在 %s，不会覆盖。请重新选择父目录。\n' "$destination" >&2
            continue
        fi
        if mkdir -m 0700 -- "$destination"; then
            printf '安装目录：%s\n' "$destination" >&2
            printf '%s\n' "$destination"
            return 0
        fi
        echo "无法创建 rustmaid 目录，请重新选择父目录。" >&2
    done
}
