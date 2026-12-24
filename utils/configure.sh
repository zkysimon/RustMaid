#!/usr/bin/env bash
set -euo pipefail
source "$(dirname -- "$0")/install-common.sh"
root=${RUSTMAID_ROOT:-${PAGERMAID_ROOT:-$(release_dir)}}
case $# in
    0) ;;
    1) case $1 in --service|--container) ;; *) root=$1 ;; esac ;;
    *) echo "Usage: bash utils/configure.sh [INSTANCE_DIR]" >&2; exit 2 ;;
esac
# Resolve relative instance paths from the caller's directory.
[[ $root == /* ]] || root=$PWD/$root
enter_release
binary=$(native_binary)
umask 077
if [[ $# == 0 && -t 0 && -t 1 && -z ${RUSTMAID_ROOT:-} && -z ${PAGERMAID_ROOT:-} &&
      ! -f $root/data/config.yml && ! -f $root/config.yml ]]; then
    root=$(choose_instance_directory) || exit 1
    printf '启动命令：%q --root %q run\n' "$binary" "$root"
fi
exec "$binary" --root "$root" init
