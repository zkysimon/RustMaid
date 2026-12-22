#!/usr/bin/env bash
# Verify the Linux x86_64 release in a fresh filesystem and network namespace.
set -euo pipefail
if [[ $# != 2 ]]; then
    echo "Usage: bash rust-tests/check-no-python.sh APP PING_PACKAGE" >&2
    exit 2
fi
app=$(realpath "$1")
package=$(realpath "$2")
test -x "$app"
test -f "$package/plugin.toml"
test -f "$package/plugin.wasm"
umask 077
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
install -d "$scratch"/{bin,lib/x86_64-linux-gnu,tmp,instance,guest}
install -m 755 "$app" "$scratch/bin/rustmaid"
while read -r lib; do
    cp -L -- "$lib" "$scratch/lib/x86_64-linux-gnu/$(basename "$lib")"
done < <(ldd "$app" | awk '/=> \// {print $3}')
interpreter=$(readelf -l "$app" | sed -n 's/.*Requesting program interpreter: \(.*\)]/\1/p')
test -f "$interpreter"
install -D -m 755 "$interpreter" "$scratch$interpreter"
cp "$package/plugin.toml" "$package/plugin.wasm" "$scratch/guest/"
printf '%s\n' '{"id":9,"chat_id":-1000000000901,"outgoing":true,"text":",pm:ping","topic_id":17}' > "$scratch/input.ndjson"
files=$(find "$scratch" -mindepth 1 -type f \( -iname '*python*' -o -name '*.py' \) -print | wc -l)
test "$files" -eq 0
echo "Python interpreters, libraries or source files under root: $files"
unshare_bin=$(command -v unshare)
chroot_bin=$(command -v chroot)
inside() {
    env -i PATH=/bin HOME=/tmp "$unshare_bin" --user --map-root-user --net \
        "$chroot_bin" "$scratch" /bin/rustmaid --root /instance "$@"
}
inside init
inside plugin install /guest
response=$(inside replay /input.ndjson)
printf '%s\n' "$response"
expected='{"action":{"chat_id":-1000000000901,"extra":{"topic_id":17},"message_id":9,"op":"reply","text":"pong"},"type":"action"}'
test "$response" = "$expected"
