#!/bin/sh
# Disposable, offline image only. Model an already-verified slot with a copy of
# the real packaged binaries; archive downloads/digests and wheel preparation
# are covered independently by the release preparer tests.
set -eu
umask 077
app() { /bin/sh /usr/local/bin/rustmaid-entrypoint "$@"; }
base=/opt/rustmaid
scope=$(cat "$base/.image-release-updates")
commit=${scope%%-*}
store=".rustmaid-releases/$scope/.rustmaid-updates"
test ! -w "$base"
app update --rollback | grep -F 'is already selected.'
test -d "$store/versions" && test ! -e "$store/selection.json"
app init
printf 'preserve me\n' >plugins/instance-marker
sha256sum data/config.yml plugins/instance-marker > expected.sha256

slot="$store/versions/$commit"
mkdir -m 700 -p "$slot/bin"
cp "$base/bin/rustmaid" "$slot/bin/"
cp "$base/RELEASE-INFO.json" "$slot/"
if test -x "$base/bin/pagermaid-legacy-host"; then
    mkdir -m 700 "$slot/legacy"
    cp "$base/bin/pagermaid-legacy-host" "$slot/bin/"
    cp "$base/legacy/RELEASE-INFO.json" "$slot/legacy/"
fi
"$slot/bin/rustmaid" --rustmaid-image-update-probe-v1 | grep '^rustmaid '
printf '{"stable":{"version":"%s"},"previous":"bundled","pending":null}\n' "$commit" >"$store/selection.json"
# Start once through the immutable entrypoint: the real managed child verifies
# the path back to the image and runs a command against the same instance.
app init
# Invoke another update from the selected slot (no network). It must resolve
# the base and contact GitHub, not mistake the writable instance for an install.
if output=$(app update 2>&1); then echo 'expected offline update to fail' >&2; exit 1; fi
printf '%s\n' "$output" | grep -F 'contact GitHub Releases'
app update --rollback | grep -F 'Selected RustMaid'
grep -F '"pending":"bundled"' "$store/selection.json"
app init
sha256sum --check expected.sha256
test ! -e "$base/.rustmaid-updates"
