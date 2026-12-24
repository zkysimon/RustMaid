#!/usr/bin/env bash
# Run the README commands offline with a disposable release and simulated Docker/CPython.
set -euo pipefail
export source_root=$(cd "$(dirname "$0")/.." && pwd -P)
export test_root=$(mktemp -d)
trap 'rm -rf -- "$test_root"' EXIT
cd "$test_root"
mkdir -p mock dist/bin dist/legacy/wheels dist/utils occupied/rustmaid
cp "$source_root/utils/install-common.sh" dist/utils/
touch dist/legacy/requirements.txt occupied/rustmaid/keep
cat >dist/bin/rustmaid <<'SH'
#!/bin/bash
set -eu
if [[ $* == 'init --help' ]]; then echo '--migrate-from'; exit 0; fi
if [[ ${RUSTMAID_TEST_FORCE_FALLBACK:-} == 1 ]]; then
    base="$test_root/private runtime/rustmaid"
    [[ $2 == "$base/instance" && $VIRTUAL_ENV == "$base/venv" && $PYTHONHOME == "$base/python" ]]
    "$VIRTUAL_ENV/bin/python" -I -c 'import ctypes, sys; assert sys.implementation.cache_tag == "cpython-310"; ctypes.CDLL("libpython3.10.so.1.0")'
    echo private-python-ready
    exit 0
fi
[[ $1 == --root && $2 == "$test_root/binary home/rustmaid/instance" && $3 == run ]]
[[ $VIRTUAL_ENV == "$test_root/binary home/rustmaid/venv" && $PYTHONHOME == /usr ]]
echo binary-ready
SH
cp dist/bin/rustmaid dist/bin/pagermaid-legacy-host
chmod +x dist/bin/*
case $(uname -m) in
    x86_64|amd64) package=rustmaid-linux-amd64.tar.gz ;;
    aarch64|arm64) package=rustmaid-linux-arm64.tar.gz ;;
esac
tar -czf "$package" -C dist .
sha256sum "$package" > SHA256SUMS
printf '[{"tag_name":"v1-test","draft":false,"assets":[{"name":"%s"},{"name":"SHA256SUMS"}]}]' "$package" >releases.json

cat >mock/curl <<'SH'
#!/bin/bash
set -eu
output=/dev/stdout
while (( $# > 1 )); do
    if [[ $1 == -o ]]; then output=$2; shift; fi
    shift
done
case $1 in
    https://raw.githubusercontent.com/zkysimon/RustMaid/main/*) input="$source_root/${1#*/main/}" ;;
    https://api.github.com/repos/zkysimon/RustMaid/releases*) input="$test_root/releases.json" ;;
    https://github.com/zkysimon/RustMaid/releases/download/v1-test/*) input="$test_root/${1##*/}" ;;
    https://github.com/astral-sh/python-build-standalone/releases/download/*) input="$RUSTMAID_TEST_CPYTHON_ARCHIVE" ;;
    *) exit 1 ;;
esac
cat "$input" > "$output"
SH
cat >mock/python3.10 <<'SH'
#!/bin/bash
set -eu
[[ ${RUSTMAID_TEST_FORCE_FALLBACK:-} != 1 ]] || exit 1
if [[ $2 == -B && $3 == -c ]]; then exit 0; fi
if [[ $2 == - ]]; then exec python3 "$@"; fi
[[ $2 == -m && $3 == venv ]]
mkdir -p "$4/bin"
cat >"$4/bin/python" <<'PY'
#!/bin/bash
set -eu
case "$*" in
    *'sys.base_prefix'*) echo /usr ;;
    *'pip install'*'--no-index'*'--require-hashes'*) [[ -f ${!#} ]] ;;
    *'pip check'*) ;;
    *) exit 1 ;;
esac
PY
chmod +x "$4/bin/python"
SH
cat >mock/docker <<'SH'
#!/bin/bash
set -eu
case " $* " in
    *' info '*|*' version '*|*' ps '*|*' pull '*|*' config --environment '*) ;;
    *' --services '*) echo rustmaid ;;
    *' config '*) cat docker-compose.gen.yml ;;
    *' run '*) [[ -t 0 && -d instance && $PWD == "$test_root/docker home/rustmaid" ]] ;;
    *' up -d '*) echo docker-ready ;;
    *) exit 1 ;;
esac
SH
chmod +x mock/*
export PATH="$test_root/mock:$PATH"
unset PAGERMAID_ROOT RUSTMAID_ROOT PGM_LANGUAGE RUSTMAID_MIGRATE_FROM RUSTMAID_VERSION RUSTMAID_PYTHON
unset RUSTMAID_TEST_FORCE_FALLBACK
command_line='bash <(curl -fsSL https://raw.githubusercontent.com/zkysimon/RustMaid/main/utils/quick-install.sh)'
for mode in binary docker; do
    line="$command_line $mode"
    grep -Fxq "$line" "$source_root/README.md"
    printf '%s\n' "$test_root/occupied" "$test_root/$mode home" 1 |
        SHELL=/bin/bash script -qefc "$line" /dev/null >"$mode.log" || { cat "$mode.log"; exit 1; }
    grep -q "$mode-ready" "$mode.log" || { cat "$mode.log"; exit 1; }
    test -f occupied/rustmaid/keep
done
"$test_root/binary home/rustmaid/start.sh" run | grep -q binary-ready
test -f "$test_root/docker home/rustmaid/docker-compose.yml"
(
    export RUSTMAID_TEST_FORCE_FALLBACK=1
    ln -s python3.10 mock/python3
    # This test never fetches a runtime. If supplied, use a real pinned local archive.
    if [[ -n ${RUSTMAID_TEST_CPYTHON_ARCHIVE:-} ]]; then
        printf '%s\n' "$test_root/private runtime" |
            SHELL=/bin/bash script -qefc "$command_line binary" /dev/null >runtime.log || { cat runtime.log; exit 1; }
        grep -q private-python-ready runtime.log
        "$test_root/private runtime/rustmaid/start.sh" run | grep -q private-python-ready
    fi
    export RUSTMAID_TEST_CPYTHON_ARCHIVE="$test_root/bad-python"
    printf 'not a verified interpreter' >"$RUSTMAID_TEST_CPYTHON_ARCHIVE"
    if printf '%s\n' "$test_root/unsafe" | SHELL=/bin/bash script -qefc "$command_line binary" /dev/null >bad-python.log; then
        exit 1
    fi
    grep -q 'python.tar.gz' bad-python.log
    test ! -e unsafe/rustmaid
    rm mock/python3
)
printf 'bad archive' > "$package"
line="$command_line binary"
if printf '%s\n' "$test_root/corrupt" | SHELL=/bin/bash script -qefc "$line" /dev/null >reject.log; then
    exit 1
fi
test ! -e corrupt/rustmaid
echo 'Quick installation checks passed.'
