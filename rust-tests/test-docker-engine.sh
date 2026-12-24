#!/usr/bin/env bash
# Never call the host's package manager, service manager, sudo or Docker daemon.
set -euo pipefail
source "$(dirname "$0")/../utils/docker-engine.sh"
root=$(mktemp -d)
trap '/bin/rm -rf -- "$root"' EXIT
export root HOME="$root/home" TMPDIR="$root"
unset DOCKER_HOST DOCKER_CONTEXT DOCKER_CONFIG
mkdir -p "$root/bin" "$HOME"
cd "$root"
for tool in cat cp ln mktemp rm sha256sum uname grep sh; do
    ln -s "$(command -v "$tool")" "bin/$tool"
done

cat >engine <<'SH'
#!/bin/bash
case $1 in
    info) [[ -f $root/running && ( ! -f $root/restricted || ${privileged:-} == yes ) ]] ;;
    compose) [[ -f $root/compose ]] ;;
    context) echo unix:///var/run/docker.sock ;;
    *) exit 1 ;;
esac
SH
cat >bin/sudo <<'SH'
#!/bin/bash
echo sudo >>"$root/events"
if [[ $1 == -v ]]; then exit 0; fi
while [[ $1 == -* ]]; do shift; done
export privileged=yes
exec "$@"
SH
cat >installer <<'SH'
#!/bin/sh
set -eu
echo install >>"$root/events"
if [ -f "$root/install-error" ]; then exit 7; fi
ln -s "$root/engine" "$root/bin/docker"
ln -s "$root/engine" "$root/bin/dockerd"
: >"$root/compose"
# The official installer may already have started the daemon.
: >"$root/running"
SH
cat >bin/systemctl <<'SH'
#!/bin/bash
if [[ $1 == show ]]; then echo 255; exit 0; fi
echo "systemctl $*" >>"$root/events"
case "$*" in
    'enable docker') [[ ! -e $root/enable-error ]] ;;
    'start docker') : >"$root/running" ;;
    *) exit 1 ;;
esac
SH
cat >bin/curl <<'SH'
#!/bin/bash
while [[ $1 != -o ]]; do shift; done
case $3 in
    https://get.docker.com)
        echo get.docker.com >>"$root/events"
        cp "$root/installer" "$2"
        # Simulate an interrupted transfer after a partial (executable) script.
        [[ ! -e $root/download-error ]] ;;
    https://github.com/docker/compose/releases/download/*)
        echo download >>"$root/events"
        cp "$root/download" "$2" ;;
    *) exit 1 ;;
esac
SH
cat >bin/install <<'SH'
#!/bin/bash
echo plugin >>"$root/events"
: >"$root/compose"
SH
chmod +x engine bin/{sudo,systemctl,curl,install}
export PATH="$root/bin"
: >events

# A failed download must never reach sh. A failed installer must not start a service.
: >download-error
if ensure_docker install; then exit 1; fi
if grep -q '^install$' events; then exit 1; fi
rm download-error
: >install-error
if ensure_docker install; then exit 1; fi
if grep -q '^systemctl' events; then exit 1; fi
rm install-error
: >events
ensure_docker install
[[ $(grep -v '^sudo' events) == $'get.docker.com\ninstall\nsystemctl enable docker\nsystemctl start docker' ]]
: >events
ensure_docker install
[[ ! -s events ]]

# Reuse an existing engine without changing its boot policy.
rm running
ensure_docker install
[[ -f running ]]
[[ $(grep -v '^sudo' events) == 'systemctl start docker' ]]
if (( EUID != 0 )); then
    : >restricted
    ensure_docker install
    [[ ${docker_command[0]} == sudo ]]
    rm restricted
fi
rm running
: >events
if DOCKER_HOST=tcp://example.invalid:1234 ensure_docker install; then exit 1; fi
[[ ! -s events ]]
: >running

# A bad download must not become a CLI plugin. Test an optional real release too.
rm compose
printf 'invalid' >download
if ensure_docker install; then exit 1; fi
[[ ! -e compose ]]
grep -q download events
if [[ -n ${RUSTMAID_TEST_COMPOSE:-} ]]; then
    cp "$RUSTMAID_TEST_COMPOSE" download
    ensure_docker install
    [[ -e compose ]]
fi
echo 'Docker dependency checks passed.'
