#!/usr/bin/env bash
set -euo pipefail
source "$(dirname -- "$0")/install-common.sh"
enter_release
umask 077
mkdir -p data
# Legacy root config and sessions are migrated by pagermaid.update on startup.
[[ -e data/config.yml || -e config.yml ]] && exit 0

exec "${PAGERMAID_PYTHON:-python3}" -c '
import json
import os
import re
import sys
import tempfile
from getpass import getpass
from pathlib import Path

destination = Path("data/config.yml")
template = Path("config.gen.yml").read_text(encoding="utf-8")
if "--container" in sys.argv:
    template = template.replace("  host: \"127.0.0.1\"", "  host: \"0.0.0.0\"", 1)

def ask(label, secret=False):
    return (getpass(label) if secret else input(label)).strip()

def yes(label):
    return ask(label).lower() in {"y", "yes"}

values = {}
web_login = os.environ.get("WEB_LOGIN", "").lower() in {"1", "true", "y", "yes", "on"}
service_env = "--service" in sys.argv and Path("config.env").is_file()
if sys.stdin.isatty() and not (web_login or os.environ.get("STRING_SESSION") or service_env):
    print("首次配置。直接按回车可保留模板默认值。")
    if not os.environ.get("API_ID"):
        values["api_id"] = ask("Telegram API ID（my.telegram.org）：")
    if not os.environ.get("API_HASH"):
        values["api_hash"] = ask("Telegram API hash：", secret=True)
    if yes("使用二维码登录？[y/N] "):
        values["qrcode_login"] = "True"
    values["application_language"] = ask("应用程序语言 [zh-cn]：")
    values["application_region"] = ask("地区 [China]：")
    values["application_tts"] = ask("TTS 语言 [zh-CN]：")
    if yes("启用聊天日志？[y/N] "):
        values["log"] = "True"
        values["log_chatid"] = ask("日志对话 [me]：")

for key, value in values.items():
    if value:
        line = f"{key}: {json.dumps(value, ensure_ascii=False)}"
        template = re.sub(rf"^{key}:.*$", lambda _: line, template, count=1, flags=re.M)

# Publish a complete file without replacing another instance’s configuration.
with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as new:
    temporary = Path(new.name)
    try:
        new.write(template.encode("utf-8"))
        new.close()
        try:
            os.link(temporary, destination)
        except FileExistsError:
            pass
    finally:
        temporary.unlink(missing_ok=True)
' "$@"
