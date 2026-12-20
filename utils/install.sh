#!/usr/bin/env bash
set -euo pipefail
source "$(dirname -- "$0")/install-common.sh"
enter_release
if [[ $EUID -ne 0 ]]; then
    echo "安装 systemd 服务需要 root 权限。" >&2
    exit 1
fi

release=$(pwd -P)
if [[ -n ${VIRTUAL_ENV:-} ]]; then
    runtime_venv=$VIRTUAL_ENV
elif [[ -x venv/bin/python && ! -x .venv/bin/python ]]; then
    runtime_venv=$release/venv
else
    runtime_venv=$release/.venv
fi
runtime_python=$runtime_venv/bin/python
owner=$(stat -c '%U' -- "$release")
unit=${PAGERMAID_SERVICE:-pagermaid}.service
if [[ ! $unit =~ ^[a-zA-Z0-9][a-zA-Z0-9_.@-]*\.service$ || $release == *$'\n'* || $release == *$'\r'* || $runtime_python != /* || $runtime_python == *$'\n'* || $runtime_python == *$'\r'* ]]; then
    echo "服务名或发布目录不适用于 systemd。" >&2
    exit 1
fi

as_owner() {
    if [[ $owner == root ]]; then "$@"; else runuser -u "$owner" -- "$@"; fi
}

check_service() {
    local state directory
    state=$(systemctl show --property=LoadState --value "$unit") || [[ $state == not-found ]] || return 1
    if [[ $state != not-found ]]; then
        directory=$(systemctl show --property=WorkingDirectory --value "$unit")
        if [[ $directory != "$release" ]]; then
            echo "$unit 属于其他工作目录。请用 PAGERMAID_SERVICE 选择此实例的服务名。" >&2
            return 1
        fi
    fi
}

install_system_packages() {
    if command -v apt-get >/dev/null; then
        apt-get update
        apt-get install -y python3 python3-dev python3-pip python3-venv build-essential cargo pkg-config \
            git curl wget libffi-dev libssl-dev libmagic1 libzbar0 imagemagick ffmpeg \
            figlet fortune-mod tesseract-ocr tesseract-ocr-eng tesseract-ocr-chi-sim
        apt-get install -y neofetch || apt-get install -y fastfetch
    elif command -v dnf >/dev/null || command -v yum >/dev/null; then
        local manager=dnf
        command -v dnf >/dev/null || manager=yum
        "$manager" install -y epel-release
        "$manager" install -y python3 python3-devel python3-pip gcc gcc-c++ make cargo pkgconfig \
            git curl wget openssl-devel libffi-devel file-libs zbar ImageMagick figlet \
            tesseract tesseract-langpack-eng tesseract-langpack-chi_sim
        "$manager" install -y neofetch || "$manager" install -y fastfetch
        "$manager" install -y ffmpeg || "$manager" install -y ffmpeg-free
    else
        echo "请按 INSTALL.md 在此系统上安装 Python 与系统工具。" >&2
        return 1
    fi
}

install_dependencies() {
    install_system_packages
    local python=${PAGERMAID_PYTHON:-python3}
    if [[ ! -x $runtime_python ]]; then as_owner "$python" -m venv "$runtime_venv"; fi
    as_owner "$runtime_python" build.py --native-only
    # systemd and legacy plugins may need pip even if uv is on the installer's PATH.
    if ! as_owner "$runtime_python" -m pip --version >/dev/null 2>&1; then
        as_owner "$runtime_python" -m ensurepip
    fi
    if command -v uv >/dev/null; then
        as_owner env UV_PROJECT_ENVIRONMENT="$runtime_venv" uv sync --locked --inexact
    else
        as_owner "$runtime_python" -m pip install -r requirements.txt
    fi
}

login() {
    local status=0
    echo "请在终端中完成 PagerMaid 授权。登录成功后按 Ctrl+C 返回安装程序。"
    trap ':' INT
    as_owner "$runtime_python" -m pagermaid || status=$?
    trap - INT
    [[ $status == 0 || $status == 130 ]] || return "$status"
}

install_service() {
    local workdir=${release//%/%%}
    # Quote the interpreter path for the systemd command-line parser.
    local executable=${runtime_python//%/%%}
    executable=${executable//\\/\\\\}
    executable=${executable//\"/\\\"}
    executable=${executable//\$/\$\$}
    cat > "/etc/systemd/system/$unit" <<UNIT
[Unit]
Description=PagerMaid Telegram userbot
After=network-online.target

[Service]
User=$owner
WorkingDirectory=$workdir
EnvironmentFile=-$workdir/config.env
ExecStart=/usr/bin/env "$executable" -m pagermaid
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
UNIT
    systemctl daemon-reload
    systemctl enable "$unit"
    systemctl restart "$unit"
}

start_installation() {
    install_dependencies
    as_owner env PAGERMAID_PYTHON="$runtime_python" bash utils/configure.sh --service
    if [[ -t 0 && ! -f data/pagermaid.session && ! -f pagermaid.session && -z ${STRING_SESSION:-} && ! -f config.env ]]; then
        if systemctl is-active --quiet "$unit"; then systemctl stop "$unit"; fi
        login
    fi
    install_service
}

cleanup() {
    if [[ -f /etc/systemd/system/$unit ]]; then
        systemctl disable --now "$unit"
        rm -- "/etc/systemd/system/$unit"
        systemctl daemon-reload
    fi
    echo "已卸载服务，发布文件与账号数据位于 $release。"
}

cleansession() {
    systemctl stop "$unit"
    as_owner bash -c '
        set -eu
        shopt -s nullglob
        files=(pagermaid*.session pagermaid*.session-* data/pagermaid*.session data/pagermaid*.session-*)
        if (( ${#files[@]} )); then
            mkdir -p data
            backup=$(mktemp -d data/session-backup.XXXXXXXX)
            for path in "${files[@]}"; do
                mkdir -p "$backup/$(dirname -- "$path")"
                mv -- "$path" "$backup/$path"
            done
            printf "原会话已保存到 %s\n" "$backup"
        fi'
    login
    systemctl start "$unit"
}

cat <<'MENU'
1) 安装 PagerMaid
2) 卸载服务
3) 重新安装 PagerMaid
4) 重新登录
5) 停止服务
6) 启动服务
7) 重启服务
8) 重新安装依赖
9) 退出
MENU
read -r -p "请输入编号：" choice
[[ $choice == 9 ]] && exit 0
check_service
case $choice in
    1|3) start_installation ;;
    2) cleanup ;;
    4) cleansession ;;
    5) systemctl stop "$unit" ;;
    6) systemctl start "$unit" ;;
    7) systemctl restart "$unit" ;;
    8) install_dependencies; install_service ;;
    *) echo "无效的选择。" >&2; exit 1 ;;
esac
