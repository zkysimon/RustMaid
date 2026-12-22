#!/usr/bin/env bash
# Extract only the two reviewed callbacks into a caller-chosen test directory.
set -euo pipefail
[[ $# == 2 ]] || { echo 'Usage: bash rust-tests/prepare-samples.sh ARCHIVE_DIRECTORY DESTINATION' >&2; exit 2; }
here=$(cd "$(dirname "$0")" && pwd -P)
archives=$(realpath -e -- "$1")
mkdir -p -- "$2"
dest=$(realpath -e -- "$2")
stage=$(mktemp -d "$dest/.stage-samples.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
pins=$(perl -MJSON::PP -0777 -ne '
    my $sources = decode_json($_);
    my $pyro = $sources->{"get_status.py"};
    my $modify = $sources->{"hyperlink.py"};
    print join("\t", @$pyro{qw(archive entry source_bytes source_sha256)}, @$modify{qw(source_sha256 license_sha256)});
' "$here/fixtures/sources.json")
IFS=$'\t' read -r zip member bytes status_hash link_hash license_hash <<< "$pins"
unzip -p "$archives/$zip" "$member" | head -c "$((bytes + 1))" >"$stage/get_status.py"
[[ $(wc -c <"$stage/get_status.py") == "$bytes" ]] || { echo 'Incorrect get_status.py size' >&2; exit 1; }
cp -- "$here/fixtures/hyperlink.py" "$here/fixtures/LICENSE-hyperlink.txt" "$stage/"
(cd "$stage" && printf '%s  %s\n' "$status_hash" get_status.py "$link_hash" hyperlink.py "$license_hash" LICENSE-hyperlink.txt | sha256sum --check --quiet --strict)
files=(get_status.py hyperlink.py LICENSE-hyperlink.txt)
for file in "${files[@]}"; do
    if [[ -e "$dest/$file" || -L "$dest/$file" ]]; then
        [[ -f "$dest/$file" && ! -L "$dest/$file" ]] && cmp -s "$stage/$file" "$dest/$file" || {
            echo "Destination already contains a different $file" >&2; exit 1;
        }
    fi
done
for file in "${files[@]}"; do
    if [[ ! -e "$dest/$file" ]]; then ln -- "$stage/$file" "$dest/$file"; fi
done
printf 'Verified get_status.py and hyperlink.py in %s\n' "$dest"
