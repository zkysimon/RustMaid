#!/usr/bin/env bash
set -euo pipefail
if [[ $# != 2 || ( $2 != core && $2 != legacy ) ]]; then
    echo 'Usage: bash .github/docker/smoke.sh IMAGE core|legacy' >&2
    exit 2
fi
image=$(docker image inspect --format '{{.Id}}' "$1")
flavor=$2
root=/rustmaid/workdir
old_root=/pagermaid/workdir
volume=$(docker volume create)
trap 'docker volume rm "$volume" >/dev/null' EXIT

run() {
    local destination=$1
    shift
    docker run --rm -i --network none --pull=never --mount "type=volume,src=$volume,dst=$destination" "$@"
}
app() { run "$root" "$image" "$@"; }
in_image() { run "$root" --entrypoint /bin/sh "$image" -eu "$@"; }

in_image <<'SH'
test "$(id -u):$(id -g)" = 10001:10001
test "$(id -un):$(id -gn)" = rustmaid:rustmaid
test -z "${RUSTMAID_ROOT+x}"
test -z "${PAGERMAID_ROOT+x}"
test "$PWD" = /rustmaid/workdir
test "$PWD" -ef /pagermaid/workdir
test ! -w /rustmaid
test -z "$(ls -A)"
test /opt/rustmaid -ef /opt/pagermaid
test -x /opt/rustmaid/bin/rustmaid
test -s /etc/ssl/certs/ca-certificates.crt
test -s /usr/share/zoneinfo/Asia/Shanghai
SH

# Test the same staging function called by the owner's -update. No credentials
# or live Telegram. A fresh rollback never needs the network.
app update --rollback | grep -F 'is already selected.'
in_image <<'SH'
scope=$(cat /opt/rustmaid/.image-release-updates)
test ! -w /opt/rustmaid
test -d ".rustmaid-releases/$scope/.rustmaid-updates/versions"
test ! -e ".rustmaid-releases/$scope/.rustmaid-updates/selection.json"
test ! -e /opt/rustmaid/.rustmaid-updates
SH
if output=$(app update 2>&1); then
    echo 'Unexpected network access during the offline image test' >&2; exit 1
fi
grep -F 'contact GitHub Releases' <<< "$output" >/dev/null
# A failed download before activation must leave the same image and account usable.
in_image <<'SH'
scope=$(cat /opt/rustmaid/.image-release-updates)
test ! -e ".rustmaid-releases/$scope/.rustmaid-updates/selection.json"
SH
# Exercise a complete supervisor round trip as Compose's arbitrary instance
# owner, with the image root read-only and the entire instance disposable.
other=$(mktemp -d)
docker run --rm -i --read-only --tmpfs /tmp:rw,exec,mode=1777 --network none --pull=never \
    --user "$(id -u):$(id -g)" --mount "type=bind,src=$other,dst=$root" \
    --entrypoint /bin/sh "$image" -eu < .github/docker/update-smoke.sh
rm -r -- "$other"

app init
in_image <<'SH'
test -d plugins
test -s data/config.yml
test "$(stat -c '%u:%g' data/config.yml)" = 10001:10001
printf '\n# Keep this smoke-test setting on restart.\n' >>data/config.yml
sha256sum data/config.yml >config.sha256
SH
app init
app apt install ping
# Reopen the same volume at the historical mount target and dispatch the installed plugin.
printf '%s\n' '{"id":7,"chat_id":23,"sender_id":1,"outgoing":true,"text":",ping"}' |
    run "$old_root" "$image" replay - |
    jq -es 'map([.type, .action.op, .action.text, .action.chat_id, .action.message_id])
        == [["action", "reply", "pong", 23, 7]] or error("Unexpected ping replay: \(.)")' >/dev/null

if [[ $flavor == core ]]; then
    in_image <<'SH'
if command -v python || command -v python2 || command -v python3; then
    echo 'Unexpected Python interpreter in the core image' >&2
    exit 1
fi
test ! -e /opt/rustmaid/bin/pagermaid-legacy-host
test -z "$(find /usr /opt/rustmaid \( -name 'libpython*.so*' -o -name 'python[23].[0-9]*' \) -print -quit)"
SH
else
    in_image <<'SH'
cat >plugins/probe_pyro.py <<'PYRO'
import sys
from PIL import Image, __version__ as pillow_version
from pagermaid import bot
from pyrogram import filters

if sys.implementation.name != "cpython" or sys.version_info[:2] != (3, 10):
    raise RuntimeError(f"Unexpected embedded interpreter: {sys.version}")
if pillow_version != "12.3.0":
    raise RuntimeError(f"Expected Pillow 12.3.0, found {pillow_version}")
if Image.new("L", (1, 1), 42).convert("RGB").getpixel((0, 0)) != (42, 42, 42):
    raise RuntimeError("Pillow grayscale to RGB conversion failed")

@bot.on_message(filters.command("dockerprobe"))
async def observe(client, message):
    pass
PYRO
cat >plugins/probe_modify.py <<'MODIFY'
from pagermaid import bot
from telethon import events

@bot.on(events.NewMessage(pattern="^dockerprobe$"))
async def observe(event):
    pass
MODIFY
SH
    app --root "$root" apt status --json |
        jq -es 'if length != 1 then error("Expected one apt status report") else .[0] end
            | .load_errors == []
            and any(.registrations[]; .plugin == "probe_pyro" and .dialect == "pyro")
            and any(.registrations[]; .plugin == "probe_modify" and .dialect == "modify")
            or error("Legacy registration check failed: \(.load_errors)")' >/dev/null
fi
# Each selection must create its instance in the private volume.
run "$old_root" --env "PAGERMAID_ROOT=$old_root/from-old-env" "$image" init
run "$root" --env "PAGERMAID_ROOT=$root/unused" --env "RUSTMAID_ROOT=$root/from-new-env" "$image" init
run "$root" --env "RUSTMAID_ROOT=$root/unused" "$image" --root "$root/from-flag" init
in_image <<'SH'
test -s from-old-env/data/config.yml
test -s from-new-env/data/config.yml
test -s from-flag/data/config.yml
test ! -e unused
sha256sum --check config.sha256
SH
printf 'Verified %s (%s, %s)\n' "$1" "$flavor" "$image"
