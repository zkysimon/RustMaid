#!/usr/bin/env bash
# Offline checks. No call may reach a host Docker daemon or system manager.
set -euo pipefail
helper=$(cd "$(dirname "$0")/.." && pwd)/utils/discover-pagermaid.sh
source "$(dirname "$helper")/install-common.sh"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/exists/rustmaid" "$work/file" "$work/link"
touch "$work/exists/rustmaid/keep" "$work/file/rustmaid"
ln -s "$work/missing" "$work/link/rustmaid"
result=$(printf '%s\n' "$work/exists" "$work/file" "$work/link" "$work/host space" |
    choose_instance_directory 2>"$work/location-prompts")
[[ $result == "$work/host space/rustmaid" && -d $result && $(stat -c '%a' "$result") == 700 ]]
[[ -e $work/exists/rustmaid/keep && -f $work/file/rustmaid && -L $work/link/rustmaid ]]
[[ $(grep -c '不会覆盖' "$work/location-prompts") == 3 ]]
if choose_instance_directory </dev/null 2>/dev/null; then exit 1; fi
export work PATH="$work:$PATH"
mkdir -p "$work/legacy home/data" "$work/second" "$work/empty"
touch "$work/legacy home/data/config.yml" "$work/second/config.yml"

cat >"$work/docker" <<'SH'
#!/usr/bin/env bash
set -eu
case $1 in
    context) echo unix:///var/run/docker.sock ;;
    ps)
        [[ " $* " != *" -a "* && " $* " != *" --all "* ]]
        echo 'bad0 unrelated other/image web'
        [[ $mode != docker && $mode != both && $mode != duplicate ]] || echo 'deadbeef custom vendor/PagerMaid-Pyro:latest worker'
        ;;
    inspect)
        [[ $* == *'running'* && $* == *'AutoRemove'* && $* != *'.Env'* && ${!#} == deadbeef ]]
        printf '/pagermaid/workdir\n/pagermaid/workdir/data\t%s/legacy home/data\n/pagermaid/workdir/plugins\t%s/plugins\n' "$work" "$work"
        ;;
    start|stop) echo "docker $*" >>"$work/events" ;;
    *) exit 1 ;;
esac
SH
cat >"$work/systemctl" <<'SH'
#!/usr/bin/env bash
set -eu
scope=system
if [[ $1 == --user ]]; then scope=user; shift; fi
case $1 in
    list-units)
        [[ $* == *'--state=running'* ]]
        echo 'postgres.service loaded active running'
        if [[ $mode == "$scope" || ( $scope == system && ( $mode == both || $mode == duplicate ) ) ]]; then
            echo 'pagermaid@alice.service loaded active running'
        fi
        ;;
    show)
        [[ $* == *WorkingDirectory* && ${!#} == pagermaid@alice.service ]]
        if [[ $mode == duplicate ]]; then echo "$work/legacy home"; else echo "$work/second"; fi
        ;;
    start|stop) echo "$scope $*" >>"$work/events" ;;
    *) exit 1 ;;
esac
SH
chmod 700 "$work/docker" "$work/systemctl"
unset DOCKER_HOST
export mode
discover() { bash "$helper" discover "$work/new" en 2>"$work/prompts"; }
mode=none
[[ -z $(discover) ]]
mode=docker
first=$'docker:deadbeef\t'"$work/legacy home"
[[ $(discover </dev/null) == "$first" ]]
mode=system
second=$'system:pagermaid@alice.service\t'"$work/second"
[[ $(discover </dev/null) == "$second" ]]
mode=user
[[ $(discover </dev/null) == $'user:pagermaid@alice.service\t'"$work/second" ]]
mode=both
[[ $(discover <<<2) == "$second" ]]
[[ $(discover <<<1) == "$first" ]]
[[ -z $(discover <<<0) ]]
mode=duplicate
[[ $(discover </dev/null) == "$first" ]]
[[ -z $(bash "$helper" discover "$work/legacy home" en </dev/null) ]]
[[ ! -e $work/events ]]
bash "$helper" stop docker:deadbeef
bash "$helper" start user:pagermaid@alice.service
[[ $(cat "$work/events") == $'docker stop deadbeef\nuser start pagermaid@alice.service' ]]
echo 'Running PagerMaid discovery checks passed.'
