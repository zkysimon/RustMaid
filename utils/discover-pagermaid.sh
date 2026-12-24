#!/usr/bin/env bash
# Shared by the host-side Compose menu and embedded CLI. Discovery prints only
# a controller ID and verified host directory, separated by a tab.
set -uo pipefail
docker_command=(docker)
if [[ ${RUSTMAID_SUDO_DOCKER:-} == 1 ]]; then docker_command=(sudo -H docker); fi

# Stop only the selected instance and only immediately before copying. No
# shell evaluation of container names, unit names, or paths.
if [[ $1 == stop || $1 == start ]]; then
    action=$1
    ref=${2#*:}
    case ${2%%:*} in
        docker)
            [[ $ref =~ ^[[:xdigit:]]+$ ]] || exit 2
            exec "${docker_command[@]}" "$action" "$ref" ;;
        system|user)
            [[ $ref =~ ^[a-zA-Z0-9_.@:-]+\.service$ && $ref != -* && ${ref,,} =~ pager[-_]?maid ]] || exit 2
            flags=()
            [[ $2 != user:* ]] || flags=(--user)
            exec systemctl "${flags[@]}" "$action" "$ref" ;;
        *) exit 2 ;;
    esac
fi

[[ $1 == discover ]] || exit 2
target=$(realpath -m -- "$2" 2>/dev/null) || exit 0
case $3 in
    en) found='Detected PagerMaid installations'; choose='Select a number (0 for another directory): ' ;;
    ja) found='検出した PagerMaid インスタンス'; choose='番号を選択（別のディレクトリは 0）: ' ;;
    zh-tw) found='找到以下 PagerMaid 實例'; choose='請選擇編號（0 手動輸入其他目錄）: ' ;;
    *) found='找到以下 PagerMaid 实例'; choose='请选择编号（0 手动输入其他目录）: ' ;;
esac

# Never let a missing daemon, password prompt or privileged helper take over the wizard.
probe() {
    timeout 4s "$@" </dev/null 2>/dev/null
}

candidate() {
    local path=$1 label=$2 controller=$3 index
    [[ $path == /* && $path != *[[:cntrl:]]* && -d $path ]] || return 0
    path=$(realpath -e -- "$path" 2>/dev/null) || return 0
    [[ $path != / && $path != *[[:cntrl:]]* && $path != *:* ]] || return 0
    [[ $target/ != "$path/"* && $path/ != "$target/"* ]] || return 0
    [[ -r $path/data/config.yml && -f $path/data/config.yml ||
       -r $path/config.yml && -f $path/config.yml ]] || return 0
    for index in "${!paths[@]}"; do
        [[ ${paths[index]} -ef $path ]] && return 0
    done
    paths+=("$path")
    labels+=("$label")
    controllers+=("$controller")
}

containers() {
    local endpoint id name image service mounts dest host work
    command -v docker >/dev/null || return 0
    endpoint=${DOCKER_HOST:-}
    if [[ -z $endpoint ]]; then
        endpoint=$(probe "${docker_command[@]}" context inspect --format '{{.Endpoints.docker.Host}}') || endpoint=''
    fi
    [[ -z $endpoint || $endpoint == unix://* ]] || return 0
    while read -r id name image service; do
        [[ $id =~ ^[[:xdigit:]]+$ && $name =~ ^[a-zA-Z0-9_.-]+$ ]] || continue
        [[ ${name,,}/${image,,}/${service,,} =~ pager[-_]?maid ]] || continue
        # A stop must not delete the container. Do not request credentials.
        mounts=$(probe "${docker_command[@]}" inspect --type container --format '{{if and (eq .State.Status "running") (not .HostConfig.AutoRemove)}}{{.Config.WorkingDir}}{{range .Mounts}}{{printf "\n%s\t%s" .Destination .Source}}{{end}}{{end}}' "$id") || continue
        work=${mounts%%$'\n'*}
        while IFS=$'\t' read -r dest host; do
            [[ $host == /* ]] || continue
            case $dest in
                */data)
                    # A common Compose layout mounts sibling data/ and plugins/.
                    [[ $host == */data ]] && host=${host%/data}
                    ;;
                "$work"|*/workdir|*/pagermaid|*/PagerMaid|/app) ;;
                *) continue ;;
            esac
            candidate "$host" "Docker $name" "docker:$id"
        done <<< "$mounts"
    done < <(probe "${docker_command[@]}" ps --no-trunc --format '{{.ID}} {{.Names}} {{.Image}} {{.Label "com.docker.compose.service"}}')
}

units() {
    local unit dir kind=system
    command -v systemctl >/dev/null || return 0
    [[ ${1:-} != --user ]] || kind=user
    while read -r unit; do
        [[ $unit =~ ^[a-zA-Z0-9_.@:-]+\.service$ && $unit != -* ]] || continue
        dir=$(probe systemctl "$@" show --property=WorkingDirectory --value "$unit") || continue
        candidate "$dir" "systemd${1:+ $1} $unit" "$kind:$unit"
    done < <(
        probe systemctl "$@" list-units --type=service --state=running --plain --no-legend --no-pager |
            awk 'tolower($1) ~ /pager[-_]?maid.*\.service$/ {print $1}'
    )
}

paths=() labels=() controllers=()
containers
units
units --user
(( ${#paths[@]} )) || exit 0
printf '%s\n' "$found" >&2
for i in "${!paths[@]}"; do
    printf '  %s) %s  %s\n' "$((i+1))" "${labels[i]}" "${paths[i]}" >&2
done
selected=0
if (( ${#paths[@]} > 1 )); then
    while true; do
        read -r -p "$choose" answer || exit 2
        [[ $answer == 0 ]] && exit 0
        [[ $answer =~ ^[1-9][0-9]{0,5}$ ]] && (( answer <= ${#paths[@]} )) || continue
        selected=$((answer-1))
        break
    done
fi
printf '%s\t%s\n' "${controllers[selected]}" "${paths[selected]}"
