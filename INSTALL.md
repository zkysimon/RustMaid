# 安装 PagerMaid

PagerMaid v1.5.14 在一个 Python 环境中安装 TeamPGM 的 Pyrogram 和 Telethon。一个实例使用一个 Telegram 账号、一份配置和一个插件目录。

## 从源码运行

需要 CPython 3.10 或更高版本、与该解释器匹配的 Python 开发头文件、C++17 编译器和 Git。Debian 或 Ubuntu 可安装 `python3-venv python3-dev build-essential git`。Windows 可使用含 C++ 桌面开发工具的 Visual Studio 开发者命令行。按使用的插件和命令安装 FFmpeg、ImageMagick、libmagic、zbar、Tesseract（含所需语言包）、figlet 和 fortune。

在检出或解压的源码根目录运行以下命令。已有虚拟环境时，激活它并从安装依赖这一步开始。

```sh
python3 -m venv .venv
. .venv/bin/activate
python -m pip install -r requirements.txt
python build.py --native-only
bash utils/configure.sh
python -m pagermaid
```

在 Windows PowerShell 中可全程直接调用虚拟环境里的解释器。

```powershell
py -3.13 -m venv .venv
.\.venv\Scripts\python.exe -m pip install -r requirements.txt
.\.venv\Scripts\python.exe build.py --native-only
.\.venv\Scripts\python.exe -m pagermaid
```

首次启动缺少配置时，程序生成 `data/config.yml` 后退出。填写自己的 API ID 和 API hash，再次运行 `python -m pagermaid`。Linux 的配置向导也可以预先创建该文件。网页登录可设置 `WEB_LOGIN=true`、`WEB_ENABLE=true` 和私有的 `WEB_SECRET_KEY`。[Telegram 应用凭据](https://my.telegram.org/apps)

### 使用 uv

根目录的 `pyproject.toml` 和 `uv.lock` 描述同一套依赖，默认安装两个 SDK。uv 会为项目创建 `.venv`。同步后使用该环境的解释器编译扩展并启动。

```sh
uv sync --locked
uv run --no-sync python build.py --native-only
uv run --no-sync python -m pagermaid
```

使用已有的外部虚拟环境时，先激活它，用 `uv sync --locked --active --inexact` 同步并保留插件依赖，再从同一终端直接运行 `python build.py --native-only` 和 `python -m pagermaid`。需要 Redis 的旧插件时，加上 `--extra legacy-redis`。使用 pip 的部署继续从 `requirements.txt` 和按需选用的 `requirements-legacy-redis.txt` 安装。

## 生成独立发布目录

用目标解释器构建完整发布目录后，从该目录启动服务。

```sh
python build.py
cd build/PagerMaid
python -m pagermaid
```

`build/PagerMaid/` 包含应用、构建源文件、语言资源、许可文件和为当前 CPython 编译的本机扩展。可以把整个目录复制或打包到另一台机器，目标环境仍需安装 `requirements.txt`。更换操作系统、CPU 或 CPython ABI 时，用目标解释器把解压的目录当作源码，再运行 `python build.py --output /path/to/instance`。新实例会得到对应平台的启动器、扩展和更新清单。直接在源码目录运行也可以使用 `--native-only`。Docker 镜像在构建时生成自己的发布目录。[Docker 部署](utils/docker.md)

制作分发归档时，用 `python build.py --output /path/to/new-release` 输出到一个新目录，再打包该目录。重新构建已经运行过的实例会保留该实例的 `.venv/`、`data/` 和 `plugins/`。

## 沿用旧实例

停掉旧进程并备份工作目录，然后把原来的 `data/`、`plugins/` 和已有的 `languages/custom.yml` 带到新工作目录。保留 SQLite 会话和数据库的附属文件。程序在启动时会迁移旧根目录中的 `config.yml` 和 `pagermaid.session`。使用环境变量登录的部署继续传入原来的 `API_ID`、`API_HASH` 和 `STRING_SESSION`。原 Modify 实例可以保留其会话字符串和配置。每次仅启动一个使用该会话的进程。

依赖 Redis 的旧插件可在该环境中额外运行 `python -m pip install -r requirements-legacy-redis.txt`，并保留 `data/config.yml` 中的 `redis` 映射。内置 SQLite 存储使用 `data/data.sqlite`。

### 备份和恢复

`backup` 生成包含会话和插件数据的 `pagermaid_backup.tar.gz`。回复备份文件并执行 `recovery` 可恢复。正在使用的数据库会在下次打开前完成已验证的恢复。备份和工作目录旁的待恢复文件均应按账号会话保管。

## systemd 和 runit

在目标工作目录运行 `sudo bash utils/install.sh`。选择安装后，脚本编译本机扩展、安装锁定的依赖并用该解释器启动服务。默认服务名为 `pagermaid`，可通过 `PAGERMAID_SERVICE` 指定实例名。脚本优先使用传入的 `VIRTUAL_ENV` 或已有的项目虚拟环境，首次安装默认创建 `.venv/`。可用 `PAGERMAID_PYTHON` 指定创建虚拟环境的解释器。

systemd 从工作目录的 `config.env` 读取服务环境变量。需要让 `STRING_SESSION`、`PAGERMAID_SOURCE_DIR` 等设置在重启后生效时，把它们放入仅服务用户可读的配置。用 systemctl 查看实例状态，用 journalctl 跟踪服务日志。

```sh
sudo systemctl status pagermaid
sudo journalctl -u pagermaid -f
```

runit 服务的 `run` 文件也可以从该工作目录启动同一个模块。以下配置使用服务账号 `pagermaid` 和工作目录 `/var/lib/pagermaid`。

```sh
#!/bin/sh
cd /var/lib/pagermaid || exit 1
exec chpst -u pagermaid ./.venv/bin/python -m pagermaid
```

## 更新同一个实例

聊天命令和 Web 管理使用相同的更新程序。更新会在当前解释器中编译并安装该版本的 `requirements.txt`。

- **直接运行源码。** 独立 Git 检出的当前分支要配置指向该 PagerMaid 源码的上游。更新先核对上游提交中的项目文件，再快进并重编译。直接运行无 Git 元数据的源码归档时，使用当前目录里的源码重新编译。
- **默认发布目录。** `build/PagerMaid/` 使用其所在源码目录重建。保留 `.pagermaid-build.json`，构建器用它区分生成文件和本地文件。
- **自定义或移走的发布目录。** 将 `PAGERMAID_SOURCE_DIR` 设为维护的源码绝对路径。该目录可以是独立的 Git 检出，也可以是解压到独立目录的新源码。以下命令使用已激活的虚拟环境。

```sh
export PAGERMAID_SOURCE_DIR=/srv/pagermaid/source
python "$PAGERMAID_SOURCE_DIR/build.py" --output /srv/pagermaid/account
cd /srv/pagermaid/account
python -m pagermaid
```

有跟踪上游的源码检出会先从已配置的远端更新。无 Git 元数据的外部源码和没有跟踪上游的专用检出都使用现有本地内容。普通更新遇到生成文件的本地编辑会报出冲突。显式强制更新会将有跟踪上游的源码检出重置到该上游，并允许构建器替换清单中记录的已修改文件。配置、账号会话、插件和未受清单管理的本地文件由实例保留。

Windows NTFS 上，正在运行的进程可以继续使用已加载的本机代码。更新后启动的新进程会加载新版本的启动器和扩展。
