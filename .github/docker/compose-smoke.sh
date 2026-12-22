#!/usr/bin/env bash
set -euo pipefail

# Run the actual menu against a disposable new-style and old-style Compose project.
image=$1
repo=$PWD
for service in rustmaid pagermaid; do
    (
        testdir=$(mktemp -d)
        cd "$testdir"
        export COMPOSE_PROJECT_NAME="rustmaid-menu-$service-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"
        trap 'docker compose -f docker-compose.yml down --remove-orphans >/dev/null 2>&1 || :; cd /; rm -rf -- "$testdir"' EXIT
        cp -R "$repo/utils" .
        cp "$repo"/docker-compose.*.yml .
        touch Cargo.toml
        mkdir instance
        printf 'saved instance\n' >instance/marker
        mount="/$service/workdir"
        cat >docker-compose.yml <<EOF
services:
  $service:
    image: $image
    entrypoint: ["/bin/sh", "-c", "exec sleep 180"]
    command: []
    network_mode: none
    volumes:
      - "./instance:$mount"
EOF
        docker compose -f docker-compose.yml up -d --no-build --pull never "$service"
        id=$(docker compose -f docker-compose.yml ps -q "$service")
        [[ -n $id ]]
        printf '3\n' | bash utils/docker.sh
        [[ $(docker inspect --format '{{.State.Running}}' "$id") == false ]]
        printf '4\n' | bash utils/docker.sh
        [[ $(docker compose -f docker-compose.yml ps -q "$service") == "$id" ]]
        [[ $(docker exec "$id" cat "$mount/marker") == 'saved instance' ]]
    )
done
