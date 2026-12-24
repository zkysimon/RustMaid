#!/usr/bin/env bash
set -euo pipefail

printf '%s' "$GH_TOKEN" | docker login ghcr.io --username "$GITHUB_ACTOR" --password-stdin
version=${TAG//+/_}
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

check_index() {
    jq -e '([.manifests[].platform | [.os, .architecture]] | sort) ==
        [["linux","amd64"],["linux","arm64"]]' "$1" >/dev/null
}

# Build one index only. Immutable and moving aliases must be byte-identical;
# an existing immutable tag may be verified but never replaced.
pin=$version
index=$work/index.json
if docker buildx imagetools inspect --raw "$IMAGE:$pin" > "$index" 2>"$work/inspect.err"; then
    check_index "$index"
else
    grep -Eiq 'manifest unknown|not found' "$work/inspect.err" || { cat "$work/inspect.err" >&2; exit 1; }
    amd=$(cat digests/amd64); arm=$(cat digests/arm64)
    [[ $amd =~ ^sha256:[0-9a-f]{64}$ && $arm =~ ^sha256:[0-9a-f]{64}$ ]]
    docker buildx imagetools create -t "$IMAGE:$pin" "$IMAGE@$amd" "$IMAGE@$arm"
    docker buildx imagetools inspect --raw "$IMAGE:$pin" > "$index"
    check_index "$index"
    jq -e --arg amd "$amd" --arg arm "$arm" \
        '([.manifests[] | {key:.platform.architecture,value:.digest}] | from_entries) ==
         {amd64:$amd,arm64:$arm}' "$index" >/dev/null
fi
while IFS= read -r digest; do
    docker buildx imagetools inspect --format '{{json .Image}}' "$IMAGE@$digest" |
        jq -e --arg commit "$COMMIT" --arg source "$GITHUB_SERVER_URL/$GITHUB_REPOSITORY" --arg version "$TAG" '
            .config.Labels["org.opencontainers.image.revision"] == $commit and
            .config.Labels["org.opencontainers.image.source"] == $source and
            .config.Labels["org.opencontainers.image.version"] == $version and
            .config.Labels["org.opencontainers.image.title"] == "RustMaid"' >/dev/null
done < <(jq -r '.manifests[].digest' "$index")
if ! docker buildx imagetools inspect --raw "$IMAGE:$version-legacy" > "$work/alias" 2>"$work/inspect.err"; then
    grep -Eiq 'manifest unknown|not found' "$work/inspect.err" || { cat "$work/inspect.err" >&2; exit 1; }
    docker buildx imagetools create -t "$IMAGE:$version-legacy" "$IMAGE:$pin"
    docker buildx imagetools inspect --raw "$IMAGE:$version-legacy" > "$work/alias"
fi
cmp "$index" "$work/alias"
public_tags=("$version" "$version-legacy")
newest=$(python3 -B .github/docker/release.py newest-main)
if [[ $TAG == "$newest" ]]; then
    for channel in latest legacy; do
        docker buildx imagetools create -t "$IMAGE:$channel" "$IMAGE:$pin"
        docker buildx imagetools inspect --raw "$IMAGE:$channel" > "$work/channel.json"
        cmp "$index" "$work/channel.json"
        public_tags+=("$channel")
    done
fi
printf '%s\n' "- Linux amd64/arm64, one image per architecture: ${public_tags[*]}" >> "$GITHUB_STEP_SUMMARY"

# A signed-in runner can see a private package. Check a fresh anonymous registry token separately.
repo=${IMAGE#ghcr.io/}
if ! token=$(curl -fsSL --get --data-urlencode 'service=ghcr.io' \
    --data-urlencode "scope=repository:$repo:pull" https://ghcr.io/token | jq -er '.token'); then
    echo "::error::GHCR denied anonymous pull. Check the rustmaid package visibility in GitHub Packages."
    exit 1
fi
for tag in "${public_tags[@]}"; do
    curl -fsS --retry 2 -H "Authorization: Bearer $token" \
        -H 'Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json' \
        "https://ghcr.io/v2/$repo/manifests/$tag" -o "$work/anonymous.json"
    cmp "$index" "$work/anonymous.json"
done
