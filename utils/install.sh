#!/usr/bin/env bash
# Linux systemd installer for an already-built binary.
set -euo pipefail
source "$(dirname -- "$0")/install-common.sh"
root=${RUSTMAID_ROOT:-${PAGERMAID_ROOT:-$(release_dir)}}
[[ $root == /* ]] || root=$PWD/$root
enter_release
if [[ $EUID -ne 0 ]]; then echo "Run the systemd installer as root." >&2; exit 1; fi
root=$(realpath -m -- "$root")
unit=${PAGERMAID_SERVICE:-rustmaid}.service
if [[ ! $unit =~ ^[a-zA-Z0-9][a-zA-Z0-9_.@-]*\.service$ || $root =~ [[:cntrl:]] ]]; then
    echo "Invalid instance path or service name." >&2
    exit 2
fi

check_service() {
    local state directory
    state=$(systemctl show --property=LoadState --value "$unit") || [[ $state == not-found ]] || return 1
    if [[ $state != not-found ]]; then
        directory=$(systemctl show --property=WorkingDirectory --value "$unit")
        if [[ $directory != "$root" ]]; then
            echo "$unit belongs to $directory. Set PAGERMAID_SERVICE to a different name." >&2
            return 1
        fi
    fi
}

install_service() {
    local binary owner executable directory unit_file temp
    binary=$(native_binary)
    if [[ $binary =~ [[:cntrl:]] ]]; then echo "Invalid binary path." >&2; return 1; fi
    if [[ -d $root ]]; then
        owner=${PAGERMAID_USER:-$(stat -c '%U' -- "$root")}
    else
        owner=${PAGERMAID_USER:-${SUDO_USER:-root}}
        install -d -m 0700 -o "$owner" -- "$root"
    fi
    # Use a numeric UID so the unit also handles numeric directory owners safely.
    owner=$(id -u -- "$owner")
    local had_config=false
    [[ ! -f $root/config.yml && ! -f $root/data/config.yml ]] || had_config=true
    if ! systemctl is-active --quiet "$unit"; then
        (umask 077; runuser -u "$(id -nu "$owner")" -- "$binary" --root "$root" init)
    fi

    # systemd expands % specifiers in paths and $ variables in ExecStart arguments.
    directory=${root//%/%%}
    executable=${binary//\\/\\\\}
    executable=${executable//\"/\\\"}
    executable=${executable//%/%%}
    executable=${executable//\$/\$\$}
    unit_file=/etc/systemd/system/$unit
    (
        temp=$(mktemp "/etc/systemd/system/.$unit.XXXXXXXX")
        trap 'rm -f -- "$temp"' EXIT
        cat >"$temp" <<UNIT
[Unit]
Description=RustMaid Telegram userbot
Wants=network-online.target
After=network-online.target

[Service]
User=$owner
WorkingDirectory=$directory
EnvironmentFile=-$directory/config.env
ExecStart=/usr/bin/env "$executable" --root . run
UMask=0077
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
UNIT
        chmod 0644 "$temp"
        mv -T -- "$temp" "$unit_file"
    )
    systemctl daemon-reload
    systemctl enable "$unit"
    if [[ $had_config == true || ( -t 0 && -t 1 ) ]]; then
        systemctl restart "$unit"
    else
        printf 'Run the installer from a terminal to sign in, then start %s.\n' "$unit"
    fi
}

if [[ $# == 0 ]]; then
    printf '%s\n' '1) Install service' '2) Remove service' '3) Reinstall service' \
        '4) Show foreground login command' '5) Stop' '6) Start' '7) Restart' '8) Refresh unit' '9) Exit'
    read -r -p 'Choice: ' action
elif [[ $# == 1 ]]; then
    action=$1
else
    echo 'Usage: bash utils/install.sh [install|remove|stop|start|restart]' >&2
    exit 2
fi
[[ $action != 9 ]] || exit 0
if [[ -z ${PAGERMAID_ROOT:-} && -z ${RUSTMAID_ROOT:-} &&
      ! -f $root/data/config.yml && ! -f $root/config.yml ]]; then
    installed=$(systemctl show --property=WorkingDirectory --value "$unit" 2>/dev/null || true)
    if [[ $installed == /* && -f $installed/data/config.yml &&
          -f /etc/systemd/system/$unit ]] &&
       grep -Fqx 'Description=RustMaid Telegram userbot' "/etc/systemd/system/$unit"; then
        root=$installed
    elif [[ -z $installed && -t 0 && -t 1 && ( $action == install || $action == 1 ) ]]; then
        root=$(choose_instance_directory) || exit 1
        chown -h -- "${PAGERMAID_USER:-${SUDO_USER:-root}}" "$root"
    fi
fi
# Upgrade the unit created by the previous installer for this instance.
if [[ -z ${PAGERMAID_SERVICE:-} &&
      $(systemctl show --property=WorkingDirectory --value pagermaid.service 2>/dev/null) == "$root" ]]; then
    unit=pagermaid.service
fi
check_service
case $action in
    install|1|3|8) install_service ;;
    remove|2)
        if [[ -f /etc/systemd/system/$unit ]]; then
            systemctl disable --now "$unit"
            rm -- "/etc/systemd/system/$unit"
            systemctl daemon-reload
            printf 'Removed %s. Instance files are in %s.\n' "$unit" "$root"
        else
            printf 'No locally installed unit at /etc/systemd/system/%s.\n' "$unit"
        fi
        ;;
    4)
        printf 'Stop %s, then run the following as the instance owner:\n' "$unit"
        printf '%q --root %q run\n' "$(native_binary)" "$root"
        ;;
    stop|5) systemctl stop "$unit" ;;
    start|6) systemctl start "$unit" ;;
    restart|7) systemctl restart "$unit" ;;
    *) echo 'Unknown service action.' >&2; exit 2 ;;
esac
