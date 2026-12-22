#!/usr/bin/env bash
# Run from Linux with Perl's core JSON::PP, unzip and GNU coreutils.
set -euo pipefail
if [[ $# -lt 3 || $# -gt 4 || ( $3 == --native-only && $# != 3 ) ]]; then
    printf '%s\n' 'Usage: check-replay.sh APP PING_PACKAGE_OR_COMPONENT ARCHIVE_DIRECTORY [LEGACY_HOST]' \
                  '       check-replay.sh APP PING_PACKAGE_OR_COMPONENT --native-only' >&2
    exit 2
fi

here=$(cd "$(dirname "$0")" && pwd -P)
fixtures="$here/fixtures"
app=$(realpath -e -- "$1")
ping=$(realpath -e -- "$2")
if [[ -d $ping ]]; then
    manifest="$ping/plugin.toml"
    component="$ping/plugin.wasm"
else
    manifest="$here/../examples/ping/plugin.toml"
    component="$ping"
fi
responses="$fixtures/responses.ndjson"
umask 077
instance=$(mktemp -d "${TMPDIR:-/tmp}/pagermaid-rust-replay.XXXXXXXX")
trap 'rm -rf -- "$instance"' EXIT
installed="$instance/plugins"
mkdir -p "$installed/ping"
cp -- "$component" "$installed/ping/plugin.wasm"
cp -- "$manifest" "$installed/ping/plugin.toml"

args=(--root "$instance")
if [[ $3 == --native-only ]]; then
    expected_count=1
    responses="$instance/native-responses.ndjson"
    perl -MJSON::PP -ne 'print if decode_json($_)->{expect}{op} ne "raw"' \
        "$fixtures/responses.ndjson" > "$responses"
else
    expected_count=5
    bash "$here/prepare-samples.sh" "$3" "$installed" >/dev/null
    if [[ $# == 4 ]]; then
        args+=(--legacy-host "$(realpath -e -- "$4")")
    fi
fi

child_env=("PATH=$PATH" "HOME=$instance" "TMPDIR=$instance" LANG=C.UTF-8
           PYTHONNOUSERSITE=1 PYTHONDONTWRITEBYTECODE=1 PYTHONUTF8=1)
for key in LD_LIBRARY_PATH PYTHONHOME VIRTUAL_ENV; do
    if [[ -n ${!key:-} ]]; then child_env+=("$key=${!key}"); fi
done
# A PyO3 development build may name its SDK environment through its interpreter.
if [[ -z ${VIRTUAL_ENV:-} && -n ${PYO3_PYTHON:-} ]]; then
    venv=$(dirname "$(dirname "$PYO3_PYTHON")")
    if [[ -f $venv/pyvenv.cfg ]]; then child_env+=("VIRTUAL_ENV=$venv"); fi
fi
args+=(replay "$fixtures/events.ndjson" --responses "$responses")
output="$instance/stdout.ndjson"
(cd "$instance" && env -i "${child_env[@]}" timeout --kill-after=5s 120s "$app" "${args[@]}") \
    </dev/null >"$output" || {
        result=$?
        cat "$output" >&2
        exit "$result"
    }

# Check the public stdout stream independently of the replay transport's matcher.
perl -MJSON::PP - "$fixtures/expected.ndjson" "$output" "$expected_count" <<'PERL'
use strict;
use warnings;
my ($plan, $stdout, $count) = @ARGV;
open my $steps, '<:raw', $plan or die "$plan: $!";
open my $frames, '<:raw', $stdout or die "$stdout: $!";
my $json = JSON::PP->new->utf8->canonical;
my $seen = 0;
while (my $step = <$steps>) {
    my $want = $json->decode($step);
    next if $count == 1 && $want->{action}{op} eq 'raw';
    ++$seen;
    my $line = <$frames> // die "Missing stdout action $seen of $count\n";
    $json->encode($want) eq $json->encode($json->decode($line))
        or die "Action $seen differs. Expected ", $json->encode($want), ", observed $line";
}
$seen == $count or die "Expected $count records in the fixture, found $seen\n";
eof($frames) or die "Unexpected extra output after action $seen\n";
print "Matched $seen ordered offline actions.\n";
PERL
