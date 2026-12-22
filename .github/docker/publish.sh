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

for flavor in core legacy; do
    pin=$version
    if [[ $flavor == legacy ]]; then pin="$version-legacy"; fi
    index="$work/$flavor.json"
    if docker buildx imagetools inspect --raw "$IMAGE:$pin" > "$index" 2>"$work/inspect.err"; then
        # A rebuild may pull a newer base image. Preserve the original release tag.
        check_index "$index"
    else
        if ! grep -Eiq 'manifest unknown|not found' "$work/inspect.err"; then
            cat "$work/inspect.err" >&2
            exit 1
        fi
        amd=$(cat "digests/amd64-$flavor")
        arm=$(cat "digests/arm64-$flavor")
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
            jq -e --arg commit "$COMMIT" --arg source "$GITHUB_SERVER_URL/$GITHUB_REPOSITORY" \
                --arg version "$TAG" --arg title "RustMaid $flavor" '
              .config.Labels["org.opencontainers.image.revision"] == $commit and
              .config.Labels["org.opencontainers.image.source"] == $source and
              .config.Labels["org.opencontainers.image.version"] == $version and
              .config.Labels["org.opencontainers.image.title"] == $title' >/dev/null
    done < <(jq -r '.manifests[].digest' "$index")
    printf '%s\n' "- $IMAGE:$pin (linux/amd64, linux/arm64)" >> "$GITHUB_STEP_SUMMARY"
done

public_tags=("$version" "$version-legacy")
if [[ $TAG == build-* ]]; then
    # Replaying an older release can restore its pinned tags without moving the channels backwards.
    newest=$(gh api --paginate --slurp "repos/$GITHUB_REPOSITORY/releases?per_page=100" \
        --jq '[.[][] | select(.draft == false and (.tag_name | test("^build-[0-9a-f]{12}$")))]
              | max_by(.published_at) | .tag_name')
    [[ $newest =~ ^build-[0-9a-f]{12}$ ]] || { echo 'Cannot identify the published main build' >&2; exit 1; }
    if [[ $TAG == "$newest" ]]; then
        for pair in "core:$version:latest" "legacy:$version-legacy:legacy"; do
            IFS=: read -r flavor pin channel <<< "$pair"
            docker buildx imagetools create -t "$IMAGE:$channel" "$IMAGE:$pin"
            docker buildx imagetools inspect --raw "$IMAGE:$channel" > "$work/channel.json"
            cmp "$work/$flavor.json" "$work/channel.json"
            public_tags+=("$channel")
            printf '%s\n' "- $IMAGE:$channel → $IMAGE:$pin" >> "$GITHUB_STEP_SUMMARY"
        done
    fi
fi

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
    flavor=core
    if [[ $tag == "$version-legacy" || $tag == legacy ]]; then flavor=legacy; fi
    jq -es '.[0].manifests == .[1].manifests' "$work/$flavor.json" "$work/anonymous.json" >/dev/null
done
