#!/usr/bin/env bash
set -euo pipefail
source "$(dirname -- "$0")/install-common.sh"
enter_release
release=$(pwd -P)

if docker compose version >/dev/null 2>&1; then
    cli=(docker compose)
    pull_policy="    pull_policy: never"
else
    cli=(docker-compose)
    pull_policy=
fi
# Give independent release directories independent local image tags.
release_id=$(printf '%s' "$release" | sha256sum)
local_image="pagermaid-local:${release_id%% *}"

compose() {
    local files=(-f docker-compose.yml)
    [[ ! -f docker-compose.override.yml ]] || files+=(-f docker-compose.override.yml)
    [[ ! -f docker-compose.storage.yml ]] || files+=(-f docker-compose.storage.yml)
    # Existing installations may have an image-only docker-compose.yml. Overlay
    # just the image source, keeping custom ports, environment, and volumes.
    "${cli[@]}" --project-directory "$release" "${files[@]}" -f - "$@" <<LOCAL
services:
  pagermaid:
    image: $local_image
$pull_policy
    build:
      context: .
LOCAL
}

prepare_compose() {
    if [[ ! -f docker-compose.yml ]]; then
        (umask 077; cp -n docker-compose.gen.yml docker-compose.yml)
        echo "已生成 docker-compose.yml，可在其中设置容器名、Web 管理、端口和卷。"
        if [[ -t 0 ]]; then
            read -r -p "现在编辑配置？[y/N] " edit
            case $edit in [yY]|[yY][eE][sS]) "${EDITOR:-vi}" docker-compose.yml ;; esac
        fi
    fi
    mkdir -p data plugins
}

start_installation() {
    compose build pagermaid
    compose up -d --no-build pagermaid
    if [[ -t 0 ]]; then
        read -r -p "连接终端进行首次授权？[y/N] " attach
        case $attach in
            [yY]|[yY][eE][sS])
                echo "完成授权后依次按 Ctrl+P、Ctrl+Q 离开终端。"
                docker attach "$(compose ps -q pagermaid)"
                ;;
        esac
    fi
}

# A Compose override uses YAML single-quoted strings. Escape dollar signs too,
# as Compose interpolates values after parsing the YAML.
yaml_path() {
    local value=${1//\$/\$\$}
    value=${value//\'/\'\'}
    printf "'%s'" "$value"
}

mount_directory() {
    printf '      - type: bind\n        source: '
    yaml_path "$1"
    printf '\n        target: %s\n' "$2"
}

migrate_storage() (
    set -e
    local id destination mode stage state prior running
    id=$(compose ps -aq pagermaid)
    if [[ -z $id ]]; then
        echo "请先创建此项目的 PagerMaid 容器。" >&2
        return 1
    fi
    read -r -p "保存数据的宿主机目录（绝对路径）：" destination
    [[ $destination == /* && -d $destination ]] || { echo "目录不存在。" >&2; return 1; }
    destination=$(cd -- "$destination" && pwd -P)
    # Exporting into the very mount being copied would recursively copy the export.
    local sources source
    sources=$(docker inspect --format '{{range .Mounts}}{{println .Source}}{{end}}' "$id")
    while IFS= read -r source; do
        if [[ -n $source && ( $destination == "$source" || $destination == "$source/"* ) ]]; then
            echo "请选择当前容器挂载目录之外的导出位置。" >&2
            return 1
        fi
    done <<< "$sources"
    read -r -p "1) 持久化整个工作目录  2) 仅数据和插件 [2]：" mode
    mode=${mode:-2}
    case $mode in
        1) state=$destination/workdir ;;
        2) state=$destination ;;
        *) echo "无效的选择。" >&2; return 1 ;;
    esac
    if [[ ( $mode == 1 && -e $state ) || -e $state/data || -e $state/plugins ]]; then
        echo "目标已有工作目录、数据或插件，请选择空目录。" >&2
        return 1
    fi

    umask 077
    stage=$(mktemp -d "$destination/.pagermaid-export.XXXXXXXX")
    prior=$stage/previous.yml
    if [[ -f docker-compose.storage.yml ]]; then cp docker-compose.storage.yml "$prior"; fi
    running=$(docker inspect --format '{{.State.Running}}' "$id")
    local changed=false
    rollback() {
        local rc=$?
        trap - EXIT
        if (( rc != 0 )); then
            if [[ $changed == true ]]; then
                if [[ -f $prior ]]; then cp "$prior" docker-compose.storage.yml; else rm -f docker-compose.storage.yml; fi
                if [[ $running == true ]]; then compose up -d pagermaid || true; fi
            elif [[ $running == true ]]; then
                docker start "$id" >/dev/null || true
            fi
            echo "迁移未完成；已导出的文件保存在 $destination。" >&2
        fi
        exit "$rc"
    }
    trap rollback EXIT
    if [[ $running == true ]]; then docker stop "$id" >/dev/null; fi
    if [[ $mode == 1 ]]; then
        docker cp -a "$id:/pagermaid/workdir" "$stage/workdir"
        mv -- "$stage/workdir" "$state"
    else
        docker cp -a "$id:/pagermaid/workdir/data" "$stage/data"
        docker cp -a "$id:/pagermaid/workdir/plugins" "$stage/plugins"
        mv -- "$stage/data" "$stage/plugins" "$destination/"
    fi
    # Full persistence binds the actual release so subsequent builds and edits
    # use the same code. The export also retains changes from the old container.
    local override
    override=$(mktemp ./docker-compose.storage.XXXXXXXX)
    {
        printf 'services:\n  pagermaid:\n    volumes:\n'
        if [[ $mode == 1 ]]; then mount_directory "$release" /pagermaid/workdir; fi
        mount_directory "$state/data" /pagermaid/workdir/data
        mount_directory "$state/plugins" /pagermaid/workdir/plugins
    } > "$override"
    mv -- "$override" docker-compose.storage.yml
    changed=true
    compose build pagermaid
    if [[ $running == true ]]; then
        compose up -d --no-build pagermaid
    else
        compose create --no-build pagermaid
    fi
    trap - EXIT
    rm -f -- "$prior"
    rmdir -- "$stage"
    echo "数据和插件现位于 $state。"
)

cat <<'MENU'
1) Docker 安装 PagerMaid
2) 删除容器
3) 停止容器
4) 启动容器
5) 重启容器
6) 重新构建并部署
7) 迁移持久化数据
8) 退出
MENU
read -r -p "请输入编号：" choice
[[ $choice == 8 ]] && exit 0
prepare_compose
id=$(compose ps -aq pagermaid)
if [[ -n $id ]]; then
    directory=$(docker inspect --format '{{index .Config.Labels "com.docker.compose.project.working_dir"}}' "$id")
    if [[ -n $directory && $directory != "$release" ]]; then
        echo "同名 Compose 项目属于 $directory。请为此部署设置 COMPOSE_PROJECT_NAME。" >&2
        exit 1
    fi
fi
case $choice in
    1|6) start_installation ;;
    2) compose rm --stop --force pagermaid ;;
    3) compose stop pagermaid ;;
    4) compose start pagermaid ;;
    5) compose restart pagermaid ;;
    7) migrate_storage ;;
    *) echo "无效的选择。" >&2; exit 1 ;;
esac
