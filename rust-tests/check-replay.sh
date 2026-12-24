#!/usr/bin/env bash
# Run from Linux with Perl's core JSON::PP, unzip and GNU coreutils.
set -euo pipefail
if [[ $# -lt 2 || $# -gt 3 ]]; then
    echo 'Usage: check-replay.sh APP ARCHIVE_DIRECTORY [PYTHON_WORKER]' >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd -P)
fixtures="$here/fixtures"
app=$(realpath -e -- "$1")
responses="$fixtures/responses.ndjson"
umask 077
instance=$(mktemp -d "${TMPDIR:-/tmp}/rustmaid-replay.XXXXXXXX")
trap 'rm -rf -- "$instance"' EXIT
args=(--root "$instance")
bash "$here/prepare-samples.sh" "$2" "$instance/plugins" >/dev/null
if [[ $# == 3 ]]; then args+=(--legacy-host "$(realpath -e -- "$3")"); fi
expected_count=4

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
    ++$seen;
    my $line = <$frames> // die "Missing stdout action $seen of $count\n";
    $json->encode($want) eq $json->encode($json->decode($line))
        or die "Action $seen differs. Expected ", $json->encode($want), ", observed $line";
}
$seen == $count or die "Expected $count records in the fixture, found $seen\n";
eof($frames) or die "Unexpected extra output after action $seen\n";
print "Matched $seen ordered offline actions.\n";
PERL
