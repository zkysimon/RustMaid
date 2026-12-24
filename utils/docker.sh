#!/usr/bin/env bash
set -euo pipefail
source "$(dirname -- "$0")/install-common.sh"
enter_release
release=$(pwd -P)

source "$release/utils/docker-engine.sh"
compose_files=()
image_overrides=()
build_image=false

# Keep old project names and dotenv aliases at this boundary. Compose reads
# its own environment files; do not source them as shell scripts.
read_project_settings() {
    legacy_service=pagermaid
    local old_prefix=PAGERMAID
    legacy_root_env=${old_prefix}_ROOT
    local settings line key current old value
    legacy_exports=()
    local -A values=()
    settings=$("${docker_command[@]}" compose --project-directory "$release" -f - config --environment \
        <<<'services: {rustmaid: {image: scratch}}' |
        sed -nE "/^(COMPOSE_(FILE|PATH_SEPARATOR)|(RUSTMAID|$old_prefix)_(UID|GID|CONTAINER|INSTANCE_DIR|DOCKERFILE|IMAGE_TARGET|SOURCE_DIR|IMAGE_TAG|ROOT))=/p")
    while IFS= read -r line; do
        [[ -z $line ]] || values["${line%%=*}"]=${line#*=}
    done <<< "$settings"
    file_list=${values[COMPOSE_FILE]:-}
    path_separator=${values[COMPOSE_PATH_SEPARATOR]:-:}
    for key in UID GID CONTAINER INSTANCE_DIR DOCKERFILE IMAGE_TARGET SOURCE_DIR IMAGE_TAG ROOT; do
        current=RUSTMAID_$key
        old=${old_prefix}_$key
        value=${values[$current]:-${values[$old]:-}}
        if [[ -z $value ]]; then
            case $key in UID) value=$(id -u) ;; GID) value=$(id -g) ;; *) continue ;; esac
        fi
        export "$current=$value"
        legacy_exports+=("$old=$value")
    done
}

compose() {
    local files=("${compose_files[@]}")
    [[ ! -f docker-compose.storage.yml ]] || files+=(-f docker-compose.storage.yml)
    "${docker_command[@]}" compose --project-directory "$release" -f "$scratch/defaults.yml" "${files[@]}" "${image_overrides[@]}" "$@"
}

generate_compose() {
    if [[ $choice == 1 && -t 0 && -t 1 && -z ${RUSTMAID_INSTANCE_DIR:-} &&
          ! -e instance && ! -L instance && ! -d data && ! -d plugins && ! -f config.yml ]]; then
        if [[ -L .env || ( -e .env && ! -f .env ) ]]; then
            echo "无法安全记录安装目录，请检查 .env。" >&2
            return 1
        fi
        local selected
        selected=$(choose_instance_directory) || return 1
        # Compose reads this on subsequent runs and when invoked without the
        # menu. Only persist the path, never any Telegram credentials.
        (umask 077; printf "\nRUSTMAID_INSTANCE_DIR='%s'\n" "${selected//\'/\\\'}" >>.env)
        export RUSTMAID_INSTANCE_DIR="$selected"
    fi
    (
        set -C
        umask 077
        if [[ -d data || -d plugins || -f config.yml ]]; then
            sed 's|RUSTMAID_INSTANCE_DIR:-./instance|RUSTMAID_INSTANCE_DIR:-.|' docker-compose.gen.yml >docker-compose.yml
        else
            cat docker-compose.gen.yml >docker-compose.yml
        fi
    )
    echo "已生成 docker-compose.yml。"
}

is_source_override() {
    [[ $1 -ef docker-compose.update.yml ]] || cmp -s -- "$1" docker-compose.update.yml
}

prepare_compose() {
    local files=() discovery=() file candidate
    if [[ -n $file_list ]]; then
        IFS="$path_separator" read -r -a files <<< "$file_list"
    else
        for candidate in compose.yaml compose.yml docker-compose.yaml docker-compose.yml; do
            if [[ -f $candidate ]]; then files+=("$candidate"); break; fi
        done
        if (( ! ${#files[@]} )); then generate_compose; files=(docker-compose.yml); fi
        for candidate in compose.override.yaml compose.override.yml docker-compose.override.yaml docker-compose.override.yml; do
            if [[ -f $candidate ]]; then files+=("$candidate"); break; fi
        done
    fi

    # Discover the service before adding our defaults or bundled source overlay.
    for file in "${files[@]}"; do
        [[ $file -ef docker-compose.storage.yml ]] || is_source_override "$file" || discovery+=(-f "$file")
    done
    (( ${#discovery[@]} )) || { echo "COMPOSE_FILE 需要包含项目主文件。" >&2; return 1; }
    local services
    services=$(env "${legacy_exports[@]}" "${docker_command[@]}" compose --project-directory "$release" -f "${discovery[1]}" config --no-consistency --services)
    if ! grep -Eq "^(rustmaid|$legacy_service)$" <<< "$services"; then
        services=$(env "${legacy_exports[@]}" "${docker_command[@]}" compose --project-directory "$release" "${discovery[@]}" config --no-consistency --services)
    fi
    if grep -Fxq rustmaid <<< "$services"; then
        service=rustmaid
    elif grep -Fxq "$legacy_service" <<< "$services"; then
        service=$legacy_service
        export "${legacy_exports[@]}"
    else
        echo "Compose 项目中找不到 RustMaid 服务。" >&2
        return 1
    fi
    workdir=/$service/workdir
    source_override=docker-compose.update.yml
    if [[ $service == "$legacy_service" && -f $source_override ]]; then
        # Keep the checked-in source override usable with an old saved project.
        sed "/^services:/,/^[^ ]/{s/^  rustmaid:$/  $service:/;}" "$source_override" >"$scratch/source.yml"
        source_override=$scratch/source.yml
    fi
    for file in "${files[@]}"; do
        if is_source_override "$file"; then
            compose_files+=(-f "$source_override")
        elif [[ ! $file -ef docker-compose.storage.yml ]]; then
            compose_files+=(-f "$file")
        fi
    done

    local project=("${compose_files[@]}") targets parent
    [[ ! -f docker-compose.storage.yml ]] || project+=(-f docker-compose.storage.yml)
    targets=$("${docker_command[@]}" compose --project-directory "$release" "${project[@]}" config --no-consistency "$service" |
        awk '$1 == "target:" {print $2}')
    printf 'services:\n  %s:\n    user: "${RUSTMAID_UID:-10001}:${RUSTMAID_GID:-10001}"\n' "$service" >"$scratch/defaults.yml"

    # An existing root mount already persists the lock and all its contents.
    # Only supply a parent for projects that would otherwise lack one.
    parent=
    for candidate in "${RUSTMAID_ROOT:-}" "$workdir" /rustmaid/workdir "/$legacy_service/workdir"; do
        [[ $candidate == /* ]] || continue
        if grep -Fxq -- "$candidate" <<< "$targets"; then parent=$candidate; break; fi
    done
    if [[ -n $parent ]]; then
        workdir=$parent
    else
        for candidate in "$workdir" /rustmaid/workdir "/$legacy_service/workdir"; do
            if grep -Fxq -e "$candidate/data" -e "$candidate/plugins" <<< "$targets"; then workdir=$candidate; break; fi
        done
        cat >>"$scratch/defaults.yml" <<BASE
    volumes:
      - type: bind
        source: \${RUSTMAID_INSTANCE_DIR:-./instance}
        target: $workdir
        bind:
          create_host_path: false
BASE
    fi

    local state=${RUSTMAID_INSTANCE_DIR:-}
    if [[ -z $state ]] && grep -Fq 'INSTANCE_DIR:-.}' "${files[0]}"; then state=.; fi
    instance_dir=$(realpath -m -- "${state:-./instance}")
    (umask 077; mkdir -p -- "$instance_dir")
}

select_image() {
    # Only the selected service's top-level build/image keys affect this choice.
    local fields
    fields=$(compose config "$service" | awk -v service="$service:" '
        /^services:$/ { services=1; next }
        /^[^ ]/ { services=0 }
        services && NF {
            indent = match($0, /[^ ]/) - 1
            if (!level) level = indent
            if (indent == level) selected = ($1 == service)
            if (selected && indent == 2 * level && ($1 == "build:" || $1 == "image:")) print $1, $2
        }')
    [[ -n $fields ]] || { echo "无法读取 $service 服务的镜像或构建配置。" >&2; return 1; }
    local service_image source_fields=()
    service_image=$(sed -n 's/^image: //p' <<< "$fields")
    [[ -z ${RUSTMAID_DOCKERFILE:-} ]] || source_fields+=('dockerfile: ${RUSTMAID_DOCKERFILE}')
    # Old official source targets now refer to the same Python-capable image.
    if [[ -n ${RUSTMAID_IMAGE_TARGET:-} ]]; then
        case "${RUSTMAID_DOCKERFILE:-Dockerfile}:$RUSTMAID_IMAGE_TARGET" in
            Dockerfile:core|Dockerfile:legacy|Dockerfile.alpine:core|Dockerfile.alpine:legacy)
                export RUSTMAID_IMAGE_TARGET=runtime ;;
        esac
        source_fields+=('target: ${RUSTMAID_IMAGE_TARGET}')
    fi
    [[ -z ${RUSTMAID_SOURCE_DIR:-} ]] || source_fields+=('context: ${RUSTMAID_SOURCE_DIR}')
    if grep -q '^build:' <<< "$fields"; then
        build_image=true
        # Preserve custom build arguments/targets, replacing only requested fields.
        if (( ${#source_fields[@]} )) || [[ $service_image == ghcr.io/zkysimon/rustmaid[:@]* ]]; then
            {
                printf 'services:\n  %s:\n' "$service"
                if [[ $service_image == ghcr.io/zkysimon/rustmaid[:@]* ]]; then
                    printf '    image: rustmaid-local:${COMPOSE_PROJECT_NAME}\n    pull_policy: never\n'
                fi
                if (( ${#source_fields[@]} )); then
                    printf '    build:\n'
                    printf '      %s\n' "${source_fields[@]}"
                fi
            } >"$scratch/build.yml"
            image_overrides=(-f "$scratch/build.yml")
        fi
    elif (( ${#source_fields[@]} )); then
        image_overrides=(-f "$source_override")
        build_image=true
        echo "检测到源码构建变量，本次使用源码覆盖文件。"
    elif [[ -n $id && $service_image != ghcr.io/zkysimon/rustmaid[:@]* ]]; then
        # Older menus built a local image even over an image-only definition.
        local installed_image
        installed_image=$("${docker_command[@]}" inspect --format '{{.Config.Image}}' "$id")
        if [[ $installed_image == sha256:* ]]; then
            installed_image=$("${docker_command[@]}" image inspect --format '{{range .RepoTags}}{{println .}}{{end}}' "$installed_image")
        fi
        if grep -Eq "^(rustmaid|${legacy_service})-local:" <<< "$installed_image"; then
            image_overrides=(-f "$source_override")
            build_image=true
            echo "沿用此实例原有的本地源码构建。切换官方镜像请按 utils/docker.md 修改 image。"
        fi
    fi
}

select_migration() {
    local source=${RUSTMAID_MIGRATE_FROM:-}
    if [[ -z $source && $choice == 1 && -t 0 && -t 1 &&
          ! -e $instance_dir/config.yml && ! -e $instance_dir/data/config.yml ]]; then
        local answer detected
        while true; do
            read -r -p "1) 全新安装 / New  2) 从本机 PagerMaid 迁移（自动停止选中的实例）/ Import and stop selected instance [1]: " answer
            case $answer in
                1|'') break ;;
                2) detected=$(bash "$discovery_helper" discover "$instance_dir" "${PGM_LANGUAGE:-zh-cn}") || return 1
                   if [[ -n $detected ]]; then
                       IFS=$'\t' read -r migration_controller source <<< "$detected"
                   else
                       IFS= read -r -p "未发现可用实例。请先停机，再输入旧实例根目录 / Stopped PagerMaid directory: " source
                   fi
                   [[ -n $source ]] || { echo "未指定旧目录，安装已取消。" >&2; return 1; }
                   break ;;
            esac
        done
    fi
    [[ -n $source ]] || return 0
    [[ -z $id ]] || { echo "目标已有容器，请为迁移选择新的空实例。" >&2; return 1; }
    source=$(realpath -e -- "$source") || return 1
    if [[ $source == / || $source == *:* || $source == *[[:cntrl:]] ||
          ( ! -f $source/config.yml && ! -f $source/data/config.yml ) ]]; then
        echo "请选择包含 config.yml 或 data/config.yml 的旧实例根目录。" >&2
        return 1
    fi
    if [[ $source/ == "$instance_dir/"* || $instance_dir/ == "$source/"* ]]; then
        echo "迁移源与目标必须是两个独立的目录。" >&2
        return 1
    fi
    # Bind only for the one-shot importer. Never grant the service write access to the old tree.
    migration_mount=(--volume "$source:/run/rustmaid-import:ro")
}

start_installation() {
    local migration_mount=() migration_controller='' discovery_helper="$release/utils/discover-pagermaid.sh"
    select_migration
    select_image
    if [[ $build_image == true ]]; then
        echo "按 Compose 配置构建 $service。"
        DOCKER_BUILDKIT=1 compose build "$service"
    else
        compose pull "$service"
    fi
    if [[ -z $id ]]; then
        local status=0
        local terminal_args=()
        [[ -t 0 && -t 1 ]] || terminal_args=(-T)
        # Finish the image build/pull before interrupting an old service.
        if [[ -n $migration_controller ]]; then
            bash "$discovery_helper" stop "$migration_controller" || return 1
        fi
        compose run --rm --no-deps --pull never "${terminal_args[@]}" "${migration_mount[@]}" --entrypoint /bin/sh "$service" -ec '
            root=${RUSTMAID_ROOT:-$(printenv "$1" || :)}
            root=${root:-$(pwd)}
            umask 077
            if [ "$2" = import ]; then
                exec /opt/rustmaid/bin/rustmaid --root "$root" init --migrate-from /run/rustmaid-import
            fi
            # Finish login on a disposable foreground TTY. The session stays
            # on the instance volume, ready for the long-running service.
            if [ -t 0 ] && [ -t 1 ]; then
                exec /opt/rustmaid/bin/rustmaid --root "$root" init --fresh
            fi
            if [ -f "$root/data/config.yml" ] || [ -f "$root/config.yml" ]; then exit 0; fi
            /opt/rustmaid/bin/rustmaid --root "$root" init
            if [ -n "${API_ID:-}" ] && [ -n "${API_HASH:-}" ] && { [ -n "${STRING_SESSION:-}" ] || [ -n "${BOT_TOKEN:-}" ]; }; then exit 0; fi
            exit 20' sh "$legacy_root_env" "${migration_mount[0]:+import}" || status=$?
        case $status in
            0) ;;
            20) echo "无交互终端，已初始化。请在交互终端中选择 1 完成登录，或提供自动部署所需的环境变量。"; return 0 ;;
            *) if [[ -n $migration_controller ]]; then
                   echo "迁移失败，尝试恢复旧实例。" >&2
                   bash "$discovery_helper" start "$migration_controller" || echo "无法恢复旧实例，请检查服务状态。" >&2
               fi
               return "$status" ;;
        esac
    fi
    compose up -d --no-build --pull never "$service"
    echo "RustMaid 已在后台启动。"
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
    printf '\n        target: '
    yaml_path "$2"
    printf '\n'
}

# The running container may set its own root or working directory. Preserve the
# spelling of an existing mount when both standard paths alias the same data.
installed_root() {
    local root mounts candidate
    root=$("${docker_command[@]}" inspect --format '{{println "cwd" .Config.WorkingDir}}{{range .Config.Env}}{{println "env" .}}{{end}}{{range .Args}}{{println "arg" .}}{{end}}' "$1" |
        awk -v old="env $legacy_root_env=" '
            /^cwd / { cwd=substr($0, 5) }
            /^env RUSTMAID_ROOT=/ { current=substr($0, length("env RUSTMAID_ROOT=")+1) }
            index($0, old) == 1 { legacy=substr($0, length(old)+1) }
            /^arg / {
                arg=substr($0, 5)
                if (next_root) explicit=arg
                if (index(arg, "--root=") == 1) explicit=substr(arg, 8)
                next_root=(arg == "--root")
            }
            END {
                root=explicit
                if (!length(root)) root=current
                if (!length(root)) root=legacy
                if (!length(root)) root=cwd
                else if (substr(root, 1, 1) != "/") root=cwd "/" root
                print root
            }') || return 1
    [[ -n $root ]] || { echo "容器中未找到实例工作目录。" >&2; return 1; }
    root=$(realpath -ms -- "$root") || return 1
    [[ $root != / ]] || { echo "容器工作目录为 /，请先核实实例位置。" >&2; return 1; }
    if [[ $root == /rustmaid/workdir || $root == "/$legacy_service/workdir" ]]; then
        mounts=$("${docker_command[@]}" inspect --format '{{range .Mounts}}{{println .Destination}}{{end}}' "$1") || return 1
        for candidate in "$workdir" "$root" "/$legacy_service/workdir" /rustmaid/workdir; do
            if grep -Eq "^$candidate(/|$)" <<< "$mounts"; then root=$candidate; break; fi
        done
    fi
    printf '%s\n' "$root"
}

migrate_storage() (
    set -e
    local id destination mode stage state prior running instance_root
    id=$(compose ps -aq "$service")
    if [[ -z $id ]]; then
        echo "请先创建此项目的 RustMaid 容器。" >&2
        return 1
    fi
    instance_root=$(installed_root "$id")
    read -r -p "保存数据的宿主机目录（绝对路径）：" destination
    [[ $destination == /* && -d $destination ]] || { echo "目录不存在。" >&2; return 1; }
    destination=$(cd -- "$destination" && pwd -P)
    # Exporting into the very mount being copied would recursively copy the export.
    local sources source
    sources=$("${docker_command[@]}" inspect --format '{{range .Mounts}}{{println .Source}}{{end}}' "$id")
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
    stage=$(mktemp -d "$destination/.rustmaid-export.XXXXXXXX")
    prior=$stage/previous.yml
    if [[ -f docker-compose.storage.yml ]]; then cp docker-compose.storage.yml "$prior"; fi
    running=$("${docker_command[@]}" inspect --format '{{.State.Running}}' "$id")
    # A storage move reuses the installed image, even if a registry tag moved.
    local image_id
    image_id=$("${docker_command[@]}" inspect --format '{{.Image}}' "$id")
    printf 'services:\n  %s:\n    image: "%s"\n    pull_policy: never\n' "$service" "$image_id" >"$stage/image.yml"
    image_overrides+=(-f "$stage/image.yml")
    local changed=false
    rollback() {
        local rc=$?
        trap - EXIT
        if (( rc != 0 )); then
            if [[ $changed == true ]]; then
                if [[ -f $prior ]]; then cp "$prior" docker-compose.storage.yml; else rm -f docker-compose.storage.yml; fi
                if [[ $running == true ]]; then
                    compose up -d --no-build --pull never "$service" || true
                else
                    compose create --no-build --pull never "$service" || true
                fi
            elif [[ $running == true ]]; then
                "${docker_command[@]}" start "$id" >/dev/null || true
            fi
            echo "迁移未完成；已导出的文件保存在 $destination。" >&2
        fi
        exit "$rc"
    }
    trap rollback EXIT
    if [[ $running == true ]]; then "${docker_command[@]}" stop "$id" >/dev/null; fi
    if [[ $mode == 1 ]]; then
        "${docker_command[@]}" cp -a "$id:$instance_root" "$stage/workdir"
        mv -- "$stage/workdir" "$state"
    else
        "${docker_command[@]}" cp -a "$id:$instance_root/data" "$stage/data"
        "${docker_command[@]}" cp -a "$id:$instance_root/plugins" "$stage/plugins"
        mv -- "$stage/data" "$stage/plugins" "$destination/"
    fi
    # The executable resides in /opt/rustmaid. Only instance state belongs here.
    local override
    override=$(mktemp ./docker-compose.storage.XXXXXXXX)
    {
        printf 'services:\n  %s:\n    volumes:\n' "$service"
        mount_directory "$state" "$instance_root"
        mount_directory "$state/data" "$instance_root/data"
        mount_directory "$state/plugins" "$instance_root/plugins"
    } > "$override"
    mv -- "$override" docker-compose.storage.yml
    changed=true
    if [[ $running == true ]]; then
        compose up -d --no-build --pull never "$service"
    else
        compose create --no-build --pull never "$service"
    fi
    trap - EXIT
    rm -f -- "$prior" "$stage/image.yml"
    rmdir -- "$stage"
    echo "数据和插件现位于 $state。"
)

if [[ ${1:-} == install ]]; then
    choice=1
else
    cat <<'MENU'
1) Docker 安装 RustMaid
2) 删除容器
3) 停止容器
4) 启动容器
5) 重启容器
6) 更新并部署（镜像拉取或已配置的源码构建）
7) 迁移持久化数据
8) 退出
MENU
    read -r -p "请输入编号：" choice
fi
[[ $choice == 8 ]] && exit 0
if [[ $choice == 1 ]]; then
    ensure_docker install
else
    ensure_docker manage
fi
if [[ ${docker_command[0]} == sudo ]]; then export RUSTMAID_SUDO_DOCKER=1; fi
scratch=$(mktemp -d)
trap 'rm -f -- "$scratch/source.yml" "$scratch/build.yml" "$scratch/defaults.yml"; rmdir -- "$scratch"' EXIT
read_project_settings
prepare_compose
id=$(compose ps -aq "$service")
if [[ -n $id ]]; then
    directory=$("${docker_command[@]}" inspect --format '{{index .Config.Labels "com.docker.compose.project.working_dir"}}' "$id")
    if [[ -n $directory && $directory != "$release" ]]; then
        echo "同名 Compose 项目属于 $directory。请为此部署设置 COMPOSE_PROJECT_NAME。" >&2
        exit 1
    fi
fi
case $choice in
    1|6) start_installation ;;
    2) compose rm --stop --force "$service" ;;
    3) compose stop "$service" ;;
    4) compose start "$service" ;;
    5) compose restart "$service" ;;
    7) migrate_storage ;;
    *) echo "无效的选择。" >&2; exit 1 ;;
esac
