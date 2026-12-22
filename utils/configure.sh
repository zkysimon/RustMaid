#!/usr/bin/env bash
set -euo pipefail
source "$(dirname -- "$0")/install-common.sh"
root=${PAGERMAID_ROOT:-$(release_dir)}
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
exec "$binary" --root "$root" init
