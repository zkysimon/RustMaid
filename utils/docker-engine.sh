#!/usr/bin/env bash
# Docker prerequisites for the Linux quick installer and Compose menu.
# Limit elevation to the package/service operations and, when required,
# Docker itself. Keep project files and the instance owned by the caller.

docker_command=(docker)

docker_admin() (
    umask 022
    if (( EUID == 0 )); then
        "$@"
    elif command -v sudo >/dev/null; then
        sudo -- "$@"
    else
        echo "安装或启动 Docker 需要管理员权限，请用具备 sudo 权限的账号运行。" >&2
        return 1
    fi
)

install_docker_engine() (
    local tmp
    echo "未找到 Docker，正在使用 https://get.docker.com 官方脚本安装（需要管理员权限）。" >&2
    tmp=$(mktemp -d) || return 1
    trap 'rm -rf -- "$tmp"' EXIT
    # Finish downloading before starting the privileged shell.
    curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 --connect-timeout 15 \
        -o "$tmp/get-docker.sh" https://get.docker.com || return 1
    docker_admin sh "$tmp/get-docker.sh" || return 1
    command -v docker >/dev/null || { echo "安装后仍未找到 Docker CLI。" >&2; return 1; }
)

start_docker_engine() {
    echo "正在启动本机 Docker 服务（需要管理员权限）。" >&2
    if command -v systemctl >/dev/null && systemctl show --property=Version --value >/dev/null 2>&1; then
        if [[ $1 == new ]]; then
            docker_admin systemctl enable docker || return 1
        fi
        docker_admin systemctl start docker
    elif docker_ready; then
        return 0
    elif command -v rc-service >/dev/null; then
        docker_admin rc-service docker start
    elif command -v service >/dev/null; then
        docker_admin service docker start
    else
        echo "没有可用的服务管理器。在 WSL 2 中请启用 systemd 或 Docker Desktop 集成。" >&2
        return 1
    fi
}

install_compose_plugin() (
    set -eu
    local arch digest tmp plugin
    case $(uname -m) in
        x86_64|amd64) arch=x86_64; digest=cf2713394ca63900da5d00e0be12045634cea93a504e1ab2f2ae24eed7f2d359 ;;
        aarch64|arm64) arch=aarch64; digest=e169103deb35aa6633a78eca0a2a0658275d573dd689a33c839c71badfa00cce ;;
        *) echo "没有此架构的 Docker Compose 安装包。" >&2; return 1 ;;
    esac
    echo "正在安装 Docker 官方 Compose 插件 v5.8.1 ($arch)…" >&2
    tmp=$(mktemp -d) || return 1
    trap 'rm -rf -- "$tmp"' EXIT
    curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 --connect-timeout 15 \
        -o "$tmp/docker-compose" "https://github.com/docker/compose/releases/download/v5.8.1/docker-compose-linux-$arch" || return 1
    (cd "$tmp" && printf '%s  docker-compose\n' "$digest" | sha256sum --check --strict -) || return 1
    if [[ ${docker_command[0]} == sudo ]] || (( EUID == 0 )); then
        plugin=/usr/local/lib/docker/cli-plugins/docker-compose
    else
        plugin="${DOCKER_CONFIG:-$HOME/.docker}/cli-plugins/docker-compose"
    fi
    if [[ -e $plugin || -L $plugin ]]; then
        echo "已有 Compose 插件但无法运行，未覆盖 $plugin" >&2
        return 1
    fi
    if [[ ${docker_command[0]} == sudo ]] || (( EUID == 0 )); then
        docker_admin install -D -m 0755 "$tmp/docker-compose" "$plugin"
    else
        install -D -m 0755 "$tmp/docker-compose" "$plugin"
    fi
)

docker_ready() {
    "${docker_command[@]}" info --format '{{.ServerVersion}}' >/dev/null 2>&1
}

use_docker_sudo() {
    echo "当前账号无法直接访问 Docker，将通过 sudo 执行 Docker 命令。" >&2
    local key vars=COMPOSE_PROJECT_NAME,COMPOSE_FILE,COMPOSE_PATH_SEPARATOR,DOCKER_BUILDKIT
    vars+=,API_ID,API_HASH,STRING_SESSION,BOT_TOKEN,PHONE_NUMBER,QRCODE_LOGIN,PGM_LANGUAGE
    vars+=,WEB_ENABLE,WEB_HOST,WEB_LOGIN,WEB_PORT,WEB_SECRET_KEY
    for key in UID GID CONTAINER INSTANCE_DIR DOCKERFILE IMAGE_TARGET SOURCE_DIR IMAGE_TAG ROOT; do
        vars+=",RUSTMAID_$key,PAGERMAID_$key"
    done
    sudo -v || return 1
    docker_command=(sudo -H "--preserve-env=$vars" docker)
}

ensure_docker() {
    local operation=$1 engine=existing endpoint=${DOCKER_HOST:-}
    docker_command=(docker)
    if ! command -v docker >/dev/null || ! docker_ready; then
        if [[ -z $endpoint ]] && command -v docker >/dev/null; then
            endpoint=$(docker context inspect --format '{{.Endpoints.docker.Host}}' 2>/dev/null || :)
        fi
        case $endpoint in
            ''|unix:///var/run/docker.sock|unix:///run/docker.sock) ;;
            *) echo "当前 Docker 上下文不可用，保留原连接设置。请检查 DOCKER_HOST 或 docker context。" >&2; return 1 ;;
        esac
        if [[ $operation == install ]] && { ! command -v docker >/dev/null ||
            { ! command -v dockerd >/dev/null && [[ ! -x /usr/sbin/dockerd && ! -S /var/run/docker.sock && ! -f /etc/init.d/docker ]]; }; }; then
            install_docker_engine || return 1
            engine=new
        fi
        if ! docker_ready && [[ -S /var/run/docker.sock && ! -w /var/run/docker.sock ]] &&
            (( EUID != 0 )) && command -v sudo >/dev/null; then
            use_docker_sudo || return 1
        fi
        if [[ $operation == install ]] && { [[ $engine == new ]] || ! docker_ready; }; then
            start_docker_engine "$engine" || return 1
            if ! docker_ready && [[ ${docker_command[0]} != sudo ]] && (( EUID != 0 )) && command -v sudo >/dev/null; then
                use_docker_sudo || return 1
            fi
        fi
        if ! docker_ready; then
            echo "无法连接 Docker，请检查服务状态及访问权限。" >&2
            return 1
        fi
    fi
    if ! "${docker_command[@]}" compose version >/dev/null 2>&1; then
        if [[ $operation != install ]]; then
            echo "未检测到 Docker Compose，请先运行安装选项。" >&2
            return 1
        fi
        install_compose_plugin || return 1
        "${docker_command[@]}" compose version >/dev/null
    fi
}
