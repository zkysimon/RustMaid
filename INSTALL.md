# 安装 RustMaid

Rust 核心和 Python 工作进程随同一个包发布，可同时使用 Pyro 和 Modify 插件。官方预编译目标是 Linux amd64 和 arm64（glibc）；Windows 用户可通过 WSL 2 运行 Linux 容器。第三方插件有时需要额外的包或系统程序。

首次安装可直接使用 [README 的两条一键命令](README.md#一键安装)。在源码目录也可以执行 `bash utils/quick-install.sh binary` 或 `bash utils/quick-install.sh docker`。两种模式均从官方发布渠道下载程序，选择的父目录下不能已有 `rustmaid`。已有部署请走更新流程。

二进制脚本默认选用最近提供当前架构完整包及校验清单的 GitHub Release，可能包含预发布版本。可用 `RUSTMAID_VERSION` 指定发布标签。脚本依次检查 `RUSTMAID_PYTHON` 指定的解释器、`python3.10` 和 `python3`，确认 CPython ABI 与架构匹配，且能使用 `libpython`、`ensurepip` 和 `venv`。

若没有兼容环境，脚本会下载 [python-build-standalone](https://github.com/astral-sh/python-build-standalone/releases/tag/20261009) 的 CPython 3.10.22，按架构校验脚本内固定的 SHA-256，安装至 `python/`。无需替换系统解释器或修改系统 PATH。程序、虚拟环境、实例分别位于安装目录的 `release/`、`venv/`、`instance/`。在安装目录运行 `./start.sh` 即可再次启动，请保留 `python/` 和 `venv/` 的相对位置。

## 用 Docker Compose 安装

推荐使用官方镜像 `ghcr.io/zkysimon/rustmaid:latest`。Docker 自动选择架构；镜像带好 CPython 和两个 SDK。先按[首次启动步骤](utils/docker.md#首次启动)准备配置和授权。已有部署保留原服务、挂载及环境变量，在原项目目录执行：

```sh
docker compose pull && docker compose up -d --no-build
```

**从 alpha.3 或更早的 Core / Legacy 迁移时，这是必需的一次宿主机操作。** 如果固定了旧标签，先改成已发布的新版或 `latest`。原来跟随 `legacy` 的部署不用改标签。旧版本的应用更新器只认识拆分归档，不能靠 `-update` 跨过这次格式变更。[固定版本及回退](utils/docker.md#固定版本与回退)

## 从二进制包启动

在[Releases](https://github.com/zkysimon/RustMaid/releases)选同一版本的 `SHA256SUMS` 和**一个**归档：`uname -m` 为 `x86_64` 时选 `rustmaid-linux-amd64.tar.gz`，为 `aarch64` 时选 `rustmaid-linux-arm64.tar.gz`。使用支持该 glibc 构建和 CPython 3.10（含 libpython 动态库及 venv）的主机。在新的空目录中检查并解压；原实例路径与程序路径要分开：

```sh
case "$(uname -m)" in x86_64) arch=amd64 ;; aarch64) arch=arm64 ;; *) echo '不支持的架构' >&2; exit 1 ;; esac
archive="rustmaid-linux-$arch.tar.gz"
awk -v f="$archive" '$2 == f' SHA256SUMS | sha256sum --strict -c - && tar -xzf "$archive"
```

以下均在新程序目录运行。为新安装创建专用虚拟环境，从包里的 wheel 离线安装固定的 SDK 依赖。升级时用原实例路径；新程序用一个新的虚拟环境（不要覆盖旧程序正在用的环境），按插件说明补齐额外依赖。可对照 `legacy/PYTHON-ABI.txt`、`legacy/sources.txt` 核对 Python 版本和 SDK 提交。

```sh
instance="$HOME/rustmaid-account"
python3.10 -m venv "$PWD/venv"
export VIRTUAL_ENV="$PWD/venv"
"$VIRTUAL_ENV/bin/python" -m pip install --no-index --no-compile --only-binary=:all: --require-hashes \
  --find-links ./legacy/wheels -r ./legacy/requirements.txt
export PYTHONHOME="$(python3.10 -I -c 'import sys; print(sys.base_prefix)')"
./bin/rustmaid --root "$instance" run
```

首次 `run` 选择语言后，可选择全新安装或从本机 PagerMaid 迁移。全新安装会引导你输入 [Telegram API 凭据](https://my.telegram.org/apps) 并选择是否设置 Web 面板密钥。接着用 Telegram 扫码，或输入带国家或地区代码的手机号码和验证码。账号开启两步验证时，还需输入密码。登录后服务继续在前台运行。窗口太小时可按提示调整终端尺寸，或输入 `2` 改用手机号码。

如需单独初始化，用 `./bin/rustmaid --root "$instance" init` 在授权后退出。初始化保留已有配置。自动部署可用 `init --non-interactive --language en` 跳过交互，并通过环境提供 `API_ID`、`API_HASH` 和已有的 `STRING_SESSION`。语言代码支持 `zh-cn`、`zh-tw`、`en`、`ja`。未指定时优先使用 `PGM_LANGUAGE`，无交互且未指定语言时使用简体中文。

输入的应用凭据和可选 Web 密钥保存在 `$instance/data/config.yml` 中，环境变量中的密钥不会复制到文件。验证码与两步验证密码仅用于本次登录。请限制实例目录的读写权限。CLI 管理、备份及回放会独占实例，使用前先停止占用该实例的其他进程。

### 配置与日志

新实例使用 `config.gen.yml` 生成 `data/config.yml`。首次启动以后直接编辑实例配置。升级保留现有文件，旧插件仍可读取原来的扩展字段。`-lang` 切换内置命令和 Python SDK 的语言，不会重新导入插件。插件在模块导入时生成的固定文本需要手动 `-reload` 才会更新。

`data/config.yml` 中的 `health.worker_concurrency` 控制同时处理的消息数，取值为 1 到 256，默认 64，重启后生效。Pyro 和 Modify 插件共用回调名额。默认给自己发出的消息和以 `/` 开头的消息预留 8 个名额。主程序最多排队 256 条消息，排队期间仍可通知等待回复的会话。工作器的回调和会话通知各有独立的并发上限，健康信息中的 `legacy_worker` 分别显示占用和等待数量。

启用 `log: true` 后，`-log` 和 `-uslog` 会将指定的文本或回复的消息发到 `log_chatid`。可填 `me`、数字会话 ID 或 `@用户名`。环境变量 `PGM_LOG`、`PGM_LOG_ID` 优先。升级前请核对旧配置中的日志目标。`-send_log` 只在本人收藏夹中使用，包含最近的运行日志和异常堆栈，最多 16 MiB。常见凭据赋值会被遮盖，转发前仍需检查日志中的敏感信息。

### 聊天备份与恢复

`-backup` 保留本地备份。要额外接收文件，请在收藏夹发送 `-backup file`。聊天附件最大 16 MiB，发送失败时本地备份仍可用。备份包含插件和数据，请妥善保管。

用 `-recovery` 回复本次运行的最新备份回执可恢复本地备份。跨重启时可在收藏夹直接回复自己上传的 `pagermaid_backup.tar.gz`。仅恢复可信的备份。恢复后 RustMaid 会重启。部署配置、账号会话和大型归档请使用离线备份与恢复。

## 从源码构建

准备 Rust 1.100.1、平台 C/C++ 工具链、带开发库及 venv 的 **CPython 3.10–3.13（启用 GIL）**。运行环境应和构建解释器的主次版本、架构和平台匹配。Linux 需要可加载的共享 libpython；Windows 源码构建需要匹配的 Python DLL 和平台工具链。以下示例针对 Linux：

```sh
git clone https://github.com/zkysimon/RustMaid.git
cd RustMaid
rustup toolchain install 1.100.1 --profile minimal
PYO3_PYTHON=/usr/bin/python3.11 cargo +1.100.1 build --locked --release -p rustmaid -p pagermaid-legacy-host
```

要生成完整可安装归档，用下列脚本同时打包主程序、工作进程、SDK wheel、配置模板和许可证。构建机还需 Bash、jq、GNU tar、gzip、GNU coreutils、Git、pip、venv 和获取锁定 SDK 依赖的网络；无需 Wasm 工具链。输出文件须尚不存在。

```sh
RUSTUP_TOOLCHAIN=1.100.1 PYO3_PYTHON=/usr/bin/python3.11 bash utils/package.sh ./rustmaid-linux-local.tar.gz
```

离线重新打包时，可把已核验为官方发布、匹配同一依赖版本及 Python ABI 的 `legacy/` 目录指定给 `RUSTMAID_PACKAGE_SDK_FROM`；脚本会对照源锁定记录、ABI 和 wheel 哈希，不会复制旧主程序。

解压和运行方式同上，将命令里的 `python3.10` 换为实际构建时的解释器。Linux 可能需在动态链接器路径中加入该 Python 的 lib 目录。工作进程若不与主程序同目录，可用 `PAGERMAID_LEGACY_HOST` 指定完整路径。[Docker 源码构建](utils/docker.md#显式从-debian-或-alpine-源码构建)

### 设置首选插件源

在 Telegram 里用 `-apt source list` 查看远程源，列表按查找顺序编号。默认先查 `git_source`，再查其余内置源，最后按添加顺序查自定义源。首次按名称安装时，实例 `packages/` 中的本地包优先于远程源。

- `-apt source prefer 3` 将当前第 3 个源移到第一位，列表用 ★ 标记首选源。
- `-apt source prefer https://example.org/plugins/` 按网址选择已添加的源。
- `-apt source prefer default` 取消首选，恢复原来的查找顺序。

选择结果以网址保存在 `data/config.yml` 的 `plugin_preferred_source`，立即生效。删除首选的自定义源也会清除选择。停机时可用 `rustmaid --root <实例目录> apt source prefer 3`。

多个远程源有同名插件时，默认采用首个匹配项。首选源缺少该插件时会继续查找。单独配置的插件兼容层仍会优先匹配对应类型的源。安装前可用 `-apt show 插件名` 核对来源。已有来源记录的插件继续从原来源更新，选择首选源不会替换现有插件。

`-apt update` 会跳过没有更新来源的手动插件，以及原来源已移除、已从原来源下架或原本地路径已不存在的插件。已安装文件和来源记录保持不变，其他插件照常更新。重新添加原来源后可以继续更新。下载失败、校验失败等错误仍会显示。

### 在 Telegram 里安装私有 Python 插件

用自己的 Telegram 账号在收藏夹、私聊或群聊中**回复可信的 `.py` 文件**，发送 `-apt install`（使用你配置的命令前缀）。无需填写插件名、指定兼容层或提前复制文件到 `packages/`。请直接发送一条新回复，编辑旧消息或给文件加说明文字不能授权安装新的私有插件。

RustMaid 直接安装回复的文件，由 Python 加载插件。无需通过源码黑名单或单独的语法检查。导入失败时会恢复该插件的原文件和安装记录，其他已安装插件原有的加载错误不会阻止安装。插件拥有运行账号的权限，文件回滚无法撤销它已执行的操作，请只安装可信的代码。

回复安装会覆盖同名的 Python 单文件插件，包括从在线插件源、本地文件或其他 Telegram 附件安装的版本。RustMaid 保留插件的启用或停用状态，不修改原始分发文件。覆盖后插件不再跟随原来源更新，下一次更新可直接回复新版文件。目录插件和检测到本机改动的受管文件不会被覆盖。要按名称从插件源安装，发送 `-apt install 插件名`。


## systemd 与 runit

Linux systemd 安装脚本使用已构建的二进制。首次在终端安装时，脚本以服务账号运行向导，在授权成功后启动服务。以下示例假定 `/srv/rustmaid/account` 已归服务账号所有。

```sh
sudo env PAGERMAID_ROOT=/srv/rustmaid/account bash utils/install.sh install
systemctl status rustmaid.service
journalctl -u rustmaid.service -f
```

`PAGERMAID_USER` 可指定服务账号，`PAGERMAID_BIN` 可指定主程序的绝对路径。脚本默认使用实例目录的所有者。新实例的默认单元名为 `rustmaid.service`。升级时指定原来的 `PAGERMAID_ROOT`，脚本会复用工作目录与该实例匹配的 `pagermaid.service`。原先使用自定义单元名的部署继续设置同一个 `PAGERMAID_SERVICE`。在实例的 `config.env` 中按 systemd EnvironmentFile 语法设置服务所需的环境变量，例如 `VIRTUAL_ENV=/srv/rustmaid/account/legacy-venv`。使用 `bash utils/install.sh remove` 并传入相同实例和服务名，可卸载 systemd 单元，保留账号和插件。

以下 runit `run` 文件假定服务账号名为 `rustmaid`。升级时沿用原账号和实例路径。

```sh
#!/bin/sh
umask 077
exec chpst -u rustmaid /opt/rustmaid/bin/rustmaid --root /srv/rustmaid/account run
```

## 从本机 PagerMaid 迁移

建议先备份旧目录。在新的空实例中选择迁移。Linux 向导会查找正在运行的 PagerMaid 容器挂载目录和 systemd 系统服务、当前用户服务的工作目录。唯一匹配时直接选用，多个匹配时选择编号。选中的实例在复制前自动停止，复制失败时尝试恢复。请使用有权读取旧目录和管理相应服务的账号。旧服务的开机启动策略不会自动修改，请避免重启主机时新旧实例同时上线。

没有检测到可用实例时，先手动停止旧进程，再按提示输入包含 `data/` 或 `config.yml` 的旧实例根目录。直接指定路径也会跳过检测和自动停机。

```sh
./bin/rustmaid --root "$HOME/rustmaid-new" run --migrate-from "$HOME/pagermaid"
```

- 新旧目录需要彼此独立，不可相同或互相包含。迁移不会覆盖目标已有的配置、数据或插件。原目录保留，不会执行旧项目的安装脚本。
- 复制旧实例的 `data/`，优先使用其中的配置，缺少时读取根目录的 `config.yml`。向导会询问缺失的 Telegram 凭据。旧会话有效时可直接登录，否则按提示授权。遇到冲突的账号会话时，先在旧实例的备份副本中确认要保留的账号。
- 插件默认不迁移。仅在信任旧插件时选择复制，已启用的插件在服务启动时可以使用账号权限。旧虚拟环境、外部 Redis 和 `.env` 不会自动迁入。若原先使用 `STRING_SESSION` 或 `BOT_TOKEN`，请将这类环境部署和本机文件迁移分开处理。
- 只想离线复制时用 `init --non-interactive --migrate-from 旧目录`。可加 `--with-plugins` 包含插件，加 `--language ja` 等参数指定新实例语言。不指定语言时离线迁移保留原配置。完成后使用新实例路径运行 `run`，不用再次传入迁移参数。

**同一份 Telegram 会话不要在两处同时运行。** 若需回退，先停止新实例，再启动旧实例。

## 迁移、更新与回退

停止使用这个账号的旧进程，在一致的状态下备份整个实例，包括根目录配置、`data/`、`plugins/`、会话、SQLite 的 WAL/SHM 文件、自定义语言文件及服务环境配置。保留原安装和原始备份，在副本上验证迁移。原来的 `data/config.yml` 优先使用。只有根目录 `config.yml` 时，`init` 会将其内容复制到新的数据目录。第三方插件的额外依赖请在新环境中按需安装。

连接时，非空的环境变量 `STRING_SESSION` 优先，字符串会话仅在内存中使用。未设置或留空时，RustMaid 优先使用已有的 `data/pagermaid-rust.session`。只有该文件也不存在时，程序才会在实例的 `data/` 目录查找 `pagermaid_unified.session`、`pagermaid_pyrogram.session`、`pagermaid.session` 和 `pagermaid_telethon.session`，以只读方式打开旧 SQLite 会话并导入。保留旧会话文件及其附属文件。若存在多账号冲突，先在备份副本上确认选用的账号。

**在控制台重新登录**时，选择「Telegram 登录」或「通行密钥登录」，完成验证并核对新旧账号 ID。确认「替换会话并重启」后，RustMaid 才会替换本地的 `data/pagermaid-rust.session`，并重启账号服务和插件。取消或超时会保留原会话。换号会沿用本实例的插件、数据和 sudo 权限，请事先检查。替换文件不会撤销 Telegram 端的旧授权，可在 Telegram 的「设置 → 设备」中管理。使用 `STRING_SESSION` 时，请先移除该变量并重启实例，再使用文件会话。

旧 Telethon 文件或字符串声明 DC1 且端点为 `149.154.175.50:443` 或 `149.154.175.60:443` 时，RustMaid 使用 Grammers 内置的生产 DC1 地址 `149.154.175.53:443`。测试数据中心的会话会被拒绝。

使用新格式的官方发行包后，账号本人发送 `-update`（CLI 为 `rustmaid update`），更新器会选取当前架构的**单个完整包**，校验主程序、Python worker 和配套依赖后才切换版。对已有的新格式版本，可以用 `rustmaid update --rollback` 选回之前已验证的应用。部署账号需要能写入程序目录下的 `.rustmaid-updates`；Docker 中使用独立实例缓存，不修改镜像。源码镜像由宿主机重建。

**从旧的拆分发行包首次升级**：不要覆盖原程序目录或沿用其中的更新状态。在新的空目录解压完整包，配置匹配的 CPython，并沿用原实例的 `--root`；只替换服务启动程序与虚拟环境路径。这样不会选回 alpha.3 缓存的旧主程序，也不需删除配置、会话、历史插件数据或旧包。原生组件从此不再执行，不会自动翻译成 Python 插件。若要退回旧版，请切换到保留的旧程序/环境；若涉及不兼容的数据格式，使用该版本的停机备份。

`-apt update` 只检查已安装的插件。`-apt update 名称` 检查单个插件。升级使用安装时的来源，已停用的插件在更新后仍保持停用。[GitHub Releases](https://github.com/zkysimon/RustMaid/releases)

源码部署请按前文重新构建完整包并切换到新的程序目录。先在停机备份的副本上确认所需插件在 `apt status` 中已加载，再启用服务。[容器内更新](utils/docker.md#在容器内更新应用) · [Docker 固定版本与回退](utils/docker.md#固定版本与回退)
