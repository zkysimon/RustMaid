# 安装 RustMaid

Rust 核心和 Python 工作进程随同一个包发布，可同时使用 Pyro 和 Modify 插件。官方预编译目标是 Linux amd64 和 arm64（glibc）；Windows 用户可通过 WSL 2 运行 Linux 容器。第三方插件有时需要额外的包或系统程序。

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
./bin/rustmaid --root "$instance" init
./bin/rustmaid --root "$instance" apt status
```

在 `$instance/data/config.yml` 填写自己的 [Telegram API 凭据](https://my.telegram.org/apps)，然后用 `./bin/rustmaid --root "$instance" run` 在前台授权。CLI 管理、备份及回放会独占实例，使用前先停止占用该实例的其他进程。账号凭据、会话文件仅应让运行账号读写。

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

### 在 Telegram 里安装私有 Python 插件

用自己的 Telegram 账号在收藏夹、私聊或群聊中**回复可信的 `.py` 文件**，发送 `-apt install`（使用你配置的命令前缀）。无需填写插件名、指定兼容层或提前复制文件到 `packages/`。请直接发送一条新回复，编辑旧消息或给文件加说明文字不能授权安装新的私有插件。

RustMaid 会静态检查附件的 Python 源码。发现动态执行代码、启动外部命令、导出 Telegram 会话等高风险操作，或无法完成检查时，会拒绝安装。检查通过后会自动安装并加载，加载失败会回滚插件文件和安装记录。**静态检查可能漏报或误报。** 插件加载后可使用运行账号的权限，回滚也无法撤销代码执行过的操作，请只安装你信任的代码。

回复安装会覆盖同名的 Python 单文件插件，包括从在线插件源、本地文件或其他 Telegram 附件安装的版本。RustMaid 保留插件的启用或停用状态，不修改原始分发文件。覆盖后插件不再跟随原来源更新，下一次更新可直接回复新版文件。目录插件和检测到本机改动的受管文件不会被覆盖。要按名称从插件源安装，发送 `-apt install 插件名`。


## systemd 与 runit

Linux systemd 安装脚本使用已构建的二进制。先用服务账号完成首次配置和前台授权，停止前台进程，再将实例交给 systemd。以下示例假定 `/srv/rustmaid/account` 已归服务账号所有。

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

## 迁移、更新与回退

停止使用这个账号的旧进程，在一致的状态下备份整个实例，包括根目录配置、`data/`、`plugins/`、会话、SQLite 的 WAL/SHM 文件、自定义语言文件及服务环境配置。保留原安装和原始备份，在副本上验证迁移。原来的 `data/config.yml` 优先使用。只有根目录 `config.yml` 时，`init` 会将其内容复制到新的数据目录。第三方插件的额外依赖请在新环境中按需安装。

连接时，非空的环境变量 `STRING_SESSION` 优先，字符串会话仅在内存中使用。未设置或留空时，RustMaid 优先使用已有的 `data/pagermaid-rust.session`。只有该文件也不存在时，程序才会在实例的 `data/` 目录查找 `pagermaid_unified.session`、`pagermaid_pyrogram.session`、`pagermaid.session` 和 `pagermaid_telethon.session`，以只读方式打开旧 SQLite 会话并导入。保留旧会话文件及其附属文件。若存在多账号冲突，先在备份副本上确认选用的账号。

旧 Telethon 文件或字符串声明 DC1 且端点为 `149.154.175.50:443` 或 `149.154.175.60:443` 时，RustMaid 使用 Grammers 内置的生产 DC1 地址 `149.154.175.53:443`。测试数据中心的会话会被拒绝。

使用新格式的官方发行包后，账号本人发送 `-update`（CLI 为 `rustmaid update`），更新器会选取当前架构的**单个完整包**，校验主程序、Python worker 和配套依赖后才切换版。对已有的新格式版本，可以用 `rustmaid update --rollback` 选回之前已验证的应用。部署账号需要能写入程序目录下的 `.rustmaid-updates`；Docker 中使用独立实例缓存，不修改镜像。源码镜像由宿主机重建。

**从旧的拆分发行包首次升级**：不要覆盖原程序目录或沿用其中的更新状态。在新的空目录解压完整包，配置匹配的 CPython，并沿用原实例的 `--root`；只替换服务启动程序与虚拟环境路径。这样不会选回 alpha.3 缓存的旧主程序，也不需删除配置、会话、历史插件数据或旧包。原生组件从此不再执行，不会自动翻译成 Python 插件。若要退回旧版，请切换到保留的旧程序/环境；若涉及不兼容的数据格式，使用该版本的停机备份。

`-apt update` 只检查已安装的插件。`-apt update 名称` 检查单个插件。升级使用安装时的来源，已停用的插件在更新后仍保持停用。[GitHub Releases](https://github.com/zkysimon/RustMaid/releases)

源码部署请按前文重新构建完整包并切换到新的程序目录。先在停机备份的副本上确认所需插件在 `apt status` 中已加载，再启用服务。[容器内更新](utils/docker.md#在容器内更新应用) · [Docker 固定版本与回退](utils/docker.md#固定版本与回退)
