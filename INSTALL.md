# 安装 RustMaid

标准包包含 Rust 可执行文件、Wasmtime 原生插件运行时和已编译的 ping 插件。运行标准包需要与构建时匹配的操作系统、CPU 架构和系统运行库。Linux 区分 glibc 和 musl，目标机的 libc 需要提供二进制使用的符号版本。Windows 运行库取决于归档的目标工具链，例如 MSVC 构建使用相应架构的 Visual C++ 运行库。只有启用历史 Python 插件的实例才需要可选兼容包和 CPython。

## 用 Docker Compose 安装

项目的 GHCR 镜像面向 Linux amd64 和 arm64。编译、镜像构建和容器运行验证由 GitHub Actions 完成，部署机拉取已公开的标签。默认的 `ghcr.io/zkysimon/rustmaid:latest` 提供原生核心与 Wasm 插件。同仓库的 `ghcr.io/zkysimon/rustmaid:legacy` 还提供 PagerMaid-Pyro 和 PagerMaid-Modify 的运行环境。公开标签可匿名拉取，实际可用版本见镜像发布记录。[镜像标签](https://github.com/zkysimon/RustMaid/pkgs/container/rustmaid) · [镜像构建记录](https://github.com/zkysimon/RustMaid/actions/workflows/images.yml)

首次部署使用 Compose 模板初始化实例、填写 Telegram API 凭据并在前台授权。已有实例继续使用原项目名、挂载和覆盖文件。完成配置后，在该项目目录启动或更新服务。[首次启动步骤](utils/docker.md#首次启动) · [旧卷迁移](utils/docker.md#现有部署与数据迁移)

```sh
docker compose pull && docker compose up -d --no-build
```

`latest` 和 `legacy` 跟随成功发布的 `main`。要固定版本，在项目 `.env` 的 `RUSTMAID_IMAGE_TAG` 中填写 GitHub Release 的标签，例如原生版 `v2.0.0-alpha.3`，兼容版 `v2.0.0-alpha.3-legacy`。[切换兼容版和按固定标签回退](utils/docker.md#切换兼容版与回退)

## 从二进制包启动

从 `v2.0.0-alpha.3` 起，GitHub Release 标签、标题和安装包中的软件版本对应。`main` 每次发布的预发布序号按提交递增；重跑同一提交会复用原编号。下载更早的构建时仍可使用对应的 `build-<12sha>` 链接。

维护者在 `Cargo.toml` 的 `[workspace.package].version` 指定版本系列及起始号。自动构建按从起始提交到当前提交的 `main` 首父链距离编号，失败的构建可能留下空号。显式推送与清单匹配的 `vX.Y.Z` 可发布正式版，随后该稳定系列的普通构建使用下一补丁版本的 `dev.N` 预发布号。要从完整源码复现某次 `main` 包的版本，用 Python 3.11+ 运行 `python3 .github/scripts/release_version.py plan <完整提交号> branch main`，将结果作为编译时的 `RUSTMAID_RELEASE_VERSION`。

按操作系统和处理器架构下载 core 归档。需要 Pyro 或 Modify 插件时，再下载同一版本和平台的 legacy 归档。发布页的 `SHA256SUMS` 列出每份安装包的校验值。Actions 只发布 Linux x64 和 ARM64 的预编译包；`main` 的两个目标都通过验证后才会公开预发行版。[Releases 下载](https://github.com/zkysimon/RustMaid/releases) · [构建记录](https://github.com/zkysimon/RustMaid/actions/workflows/build.yml)

| 操作系统 | x64 归档标识 | ARM64 归档标识 | 兼容宿主所需 CPython |
| --- | --- | --- | --- |
| Linux（glibc） | `x86_64-unknown-linux-gnu` | `aarch64-unknown-linux-gnu` | 3.10 |

Windows 原生包不再随新版本发布，已发布的 Windows 包仍可下载。Windows 新部署可通过 WSL 2 使用 Linux 容器，也可以按下文从源码编译；原生 Windows 安装不会收到新的 Windows 安装包更新。

将 core 归档解压到新的版本目录，以下命令都在该目录运行。`instance` 指向保存账号数据的实例目录，路径可以包含空格。升级时填入原实例的路径。

```sh
instance="$HOME/rustmaid-account"
./bin/rustmaid --root "$instance" init
./bin/rustmaid --root "$instance" apt install ping
./bin/rustmaid --root "$instance" apt status
```

`init` 创建 `data/config.yml` 和 `plugins/`。已有配置会保留。填写自己的 `api_id` 和 `api_hash`，然后在前台启动并按提示授权。配置和会话文件只需让运行账号读写。[申请 Telegram API 凭据](https://my.telegram.org/apps)

```sh
./bin/rustmaid --root "$instance" run
```

Windows PowerShell 中的对应命令为

```powershell
$instance = Join-Path $env:LOCALAPPDATA "rustmaid\account"
.\bin\rustmaid.exe --root $instance init
.\bin\rustmaid.exe --root $instance apt install ping
.\bin\rustmaid.exe --root $instance apt status
# 填写 $instance\data\config.yml 后启动。
.\bin\rustmaid.exe --root $instance run
```

### 离线验证原生插件

在尚未启动的测试实例中安装 ping 后，下列回放使用默认前缀，输出 JSON 操作记录，其中应包含回复文本 `pong`。每行输入是一个事件。也可以将 `-` 换为已有 JSONL 文件的路径。

```sh
printf '%s\n' '{"id":7,"chat_id":23,"sender_id":1,"outgoing":true,"text":",ping"}' |
    ./bin/rustmaid --root "$instance" replay -
```

原生包的两个文件是 `plugin.toml` 和 `plugin.wasm`。可以用 `apt disable ping` 暂停插件，再用 `apt enable ping` 启用。CLI 管理、备份和回放独占该实例，使用前先停止正在运行的进程。

## 从源码构建

首次安装先克隆官方仓库。已有源码检出可直接在仓库根目录构建。

```sh
git clone https://github.com/zkysimon/RustMaid.git
cd RustMaid
```

已验证的工具链为 Rust 1.100.1 和配套 Cargo。源码构建还需要平台 C/C++ 工具链和链接器。在 Linux 安装 C/C++ 开发环境和系统头文件。Windows 的 `*-windows-msvc` 目标可使用带有“使用 C++ 的桌面开发”和 Windows SDK 的 Visual Studio Build Tools，在其开发者终端运行 Rust。选择 `*-windows-gnu` 目标时，使用对应架构的 MinGW-w64 或 LLVM-MinGW 链接器、C 编译器及归档工具。

```sh
rustup toolchain install 1.100.1 --profile minimal
cargo +1.100.1 build --locked --release -p rustmaid
./target/release/rustmaid --root "$HOME/rustmaid-account" init
```

要生成可分发的 core 包，构建机另需 Bash、jq、GNU tar、gzip、GNU coreutils 和示例的 Rust Wasm 目标。Windows 可在上述开发者环境中启动 Git Bash 并将 jq 加入 PATH。用 Windows Rust 构建 Windows 包，用 Linux Rust 构建 Linux 包。执行以下命令时，输出目录必须存在，归档文件名应尚未使用。

```sh
rustup target add --toolchain 1.100.1 wasm32-unknown-unknown
RUSTUP_TOOLCHAIN=1.100.1 bash utils/package.sh core ./rustmaid-core.tar.gz
```

脚本通过 SDK 的 `pagermaid-plugin-pack` 将带有 WIT 元数据的 Wasm 模块编码为组件。RustMaid 使用原有的 WIT 接口 `pagermaid:plugin@1.0.0` 加载组件。打包脚本在临时实例中安装组件、核对注册，并回放命令验证 `pong` 回复。归档只收集明确指定的二进制、示例、安装脚本和许可证文件。将已经验证的原生可执行文件作为第三个参数传入，可以直接打包该文件。使用与该二进制一致的平台、工具链和锁定依赖，脚本会核对报告的版本、收集许可声明，并执行同样的离线验证。压缩包可解压到另一台兼容的机器上。需要自行构建 Debian 或 Alpine 镜像时，可显式选用源码构建覆盖文件。[Docker 源码构建选项](utils/docker.md#显式从-debian-或-alpine-源码构建)

## 可选的 Pyro / Modify 兼容包

为相同版本、平台和架构的主程序安装兼容包。`BUILD-INFO.txt` 和 `legacy/BUILD-INFO.txt` 可用于核对两个二进制的版本与构建目标。工作进程 `bin/pagermaid-legacy-host`（Windows 为 `.exe`）使用 PyO3 0.24 嵌入 **启用 GIL 的 CPython 3.10 至 3.13**。构建时需要对应解释器及开发库，运行时需要相同主次版本、字长的解释器、标准库和动态库。Linux 的动态链接器要能找到 `libpython3.X.so`，Windows 的 DLL 搜索路径要包含对应的 `python3XY.dll`。例如 Debian 12 可用 `python3.11-dev` 和 `python3.11-venv` 构建，在目标机保留 `libpython3.11` 和 `python3.11-venv`。Windows 使用包含 `Include/`、`libs/` 和 `venv` 的标准 CPython 安装。在 Linux 源码编译 CPython 时启用 `--enable-shared`。插件自带的二进制扩展也必须匹配这一 ABI。

新构建的 Legacy 归档会附带一个独立的 SDK 字节码 wheel，用于加速安装后每次完整重载。它不替换 Pyrogram 或 Telethon 的源码；CPython 会核对缓存标签、字节码版本和源内容，不适用时仍从源码加载。已部署的旧版本不会被原地改写；需要安装含缓存的兼容包后才会生效。Core 版不受影响，也不需要常驻第二个 Python 进程。

在源码目录单独构建兼容包。构建机还需 Git、pip、venv，以及获取固定 SDK 提交和依赖所需的网络连接。可用 `PYO3_PYTHON` 指向本机解释器的绝对路径。

```sh
RUSTUP_TOOLCHAIN=1.100.1 PYO3_PYTHON=/usr/bin/python3.11 bash utils/package.sh legacy ./rustmaid-legacy.tar.gz
```

将 legacy 归档解压到同一版本的 core 安装目录。包里的 `legacy/PYTHON-ABI.txt` 记录构建版本和平台，`legacy/sources.txt` 记录实际 SDK 的 Git 提交，`legacy/SDK-NOTICES.md` 和 wheel 内的许可证记录授权信息。每个兼容归档包含 Pyrogram 和 Telethon（layer 233），以及存储、HTTP、调度、权限服务和旧 Web 接口所需的 FastAPI、Starlette、AMIS。按以下示例创建专用环境，从归档提供的 wheel 和哈希清单离线安装。这里假设构建时使用 CPython 3.11。

```sh
python3.11 -m venv "$instance/legacy-venv"
export VIRTUAL_ENV="$instance/legacy-venv"
"$VIRTUAL_ENV/bin/python" -m pip install --no-index --no-compile --only-binary=:all: --require-hashes \
    --find-links ./legacy/wheels -r ./legacy/requirements.txt
export PYTHONHOME="$(python3.11 -I -c 'import sys; print(sys.base_prefix)')"
./bin/rustmaid --root "$instance" apt status
```

```powershell
py -3.11 -m venv "$instance\legacy-venv"
$env:VIRTUAL_ENV = "$instance\legacy-venv"
$pythonHome = py -3.11 -c "import sys; print(sys.base_prefix)"
$env:PATH = "$pythonHome;$env:PATH"
& "$env:VIRTUAL_ENV\Scripts\python.exe" -m pip install --no-index --no-compile --only-binary=:all: --require-hashes --find-links .\legacy\wheels -r .\legacy\requirements.txt
$env:PYTHONHOME = $pythonHome
.\bin\rustmaid.exe --root $instance apt status
```

`PYTHONHOME` 指向基础解释器，以便嵌入式 CPython 找到标准库，这对可移动的 CPython 安装尤其重要。`VIRTUAL_ENV` 指向专用虚拟环境，工作进程从中读取 site-packages。Linux 使用非系统解释器时，还要将其 `lib` 目录加入动态链接器的搜索路径。如果工作进程安装在其他目录，设置 `PAGERMAID_LEGACY_HOST` 为它的完整路径。将历史插件及其依赖分别装入实例的 `plugins/` 和该专用环境。插件需要的额外 Python 包、外部程序和动态库按插件说明安装。旧实例配置了 Redis 时，可在此虚拟环境中另装 `redis==7.4.1`。可用 `apt install /path/to/plugin.py` 安装本地文件。以 `.py.disabled` 结尾的文件保留在磁盘上，直到启用。

### 在 Telegram 里安装私有 Python 插件

安装带 Python 兼容层的版本后，用自己的 Telegram 账号在收藏夹、私聊或群聊中**回复可信的 `.py` 文件**，发送 `-apt install`（使用你配置的命令前缀）。无需填写插件名、指定兼容层或提前复制文件到 `packages/`。请直接发送一条新回复，编辑旧消息或给文件加说明文字不能授权安装新的私有插件。

RustMaid 会静态检查附件的 Python 源码。发现动态执行代码、启动外部命令、导出 Telegram 会话等高风险操作，或无法完成检查时，会拒绝安装。检查通过后会自动安装并加载，加载失败会回滚插件文件和安装记录。**静态检查可能漏报或误报。** 插件加载后可使用运行账号的权限，回滚也无法撤销代码执行过的操作，请只安装你信任的代码。

回复安装会覆盖同名的 Python 单文件插件，包括从在线插件源、本地文件或其他 Telegram 附件安装的版本。RustMaid 保留插件的启用或停用状态，不修改原始分发文件。覆盖后插件不再跟随原来源更新，下一次更新可直接回复新版文件。目录插件、原生插件和检测到本机改动的受管文件不会被覆盖。要按名称从插件源安装，发送 `-apt install 插件名`。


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

停止使用这个账号的旧进程，在一致的状态下备份整个实例，包括根目录配置、`data/`、`plugins/`、会话、SQLite 的 WAL/SHM 文件、自定义语言文件及服务环境配置。保留原安装和原始备份，在副本上验证迁移。原来的 `data/config.yml` 优先使用。只有根目录 `config.yml` 时，`init` 会将其内容复制到新的数据目录。对仍启用历史插件的实例先准备兼容包和插件依赖。

连接时，非空的环境变量 `STRING_SESSION` 优先，字符串会话仅在内存中使用。未设置或留空时，RustMaid 优先使用已有的 `data/pagermaid-rust.session`。只有该文件也不存在时，程序才会在实例的 `data/` 目录查找 `pagermaid_unified.session`、`pagermaid_pyrogram.session`、`pagermaid.session` 和 `pagermaid_telethon.session`，以只读方式打开旧 SQLite 会话并导入。保留旧会话文件及其附属文件。若存在多账号冲突，先在备份副本上确认选用的账号。

旧 Telethon 文件或字符串声明 DC1 且端点为 `149.154.175.50:443` 或 `149.154.175.60:443` 时，RustMaid 使用 Grammers 内置的生产 DC1 地址 `149.154.175.53:443`。测试数据中心的会话会被拒绝。

使用官方发行包部署时，由账号本人发送 `-update` 更新应用。更新器从 `zkysimon/RustMaid` 的 Releases 获取与当前平台匹配的 core 归档。安装了配套工作进程的部署还会获取同一提交的 legacy 归档。更新器用已校验的 wheel 在新版本的私有目录离线准备依赖，已有虚拟环境继续提供插件自带的其他依赖。全部文件校验完成后才会切换版本。部署账号需要能写入发行目录下的 `.rustmaid-updates`。若其他账号也有权改写发行文件或所用的 Python 安装，更新器会报错并保留当前版本。实例配置、会话和插件目录独立保留。也可在终端执行 `rustmaid update`。成功切换后，可用 `rustmaid update --rollback` 选回上一个已验证的发行版。新版官方 Docker 镜像也支持 `-update`，将应用版本写入独立的实例缓存，不修改镜像；旧镜像须先在宿主机换新一次。[容器内更新与回退](utils/docker.md#在容器内更新应用)。源码镜像或其他只读安装仍由宿主机更新。

`-apt update` 只检查已安装的插件。`-apt update 名称` 检查单个插件。升级使用安装时的来源，已停用的插件在更新后仍保持停用。[GitHub Releases](https://github.com/zkysimon/RustMaid/releases)

源码部署可在 RustMaid 仓库中拉取 `main` 的更新并按锁定依赖构建。启用了 Python 插件的实例也需使用匹配的 CPython 构建兼容工作进程。

```sh
git switch main
git pull --ff-only origin main
cargo build --locked --release -p rustmaid
# 使用历史 Python 插件的部署还需构建配套的工作进程
cargo build --locked --release -p pagermaid-legacy-host
```

将生成的程序放入新的版本目录，按下述步骤验证并切换服务。`apt update` 更新插件包。[源码仓库](https://github.com/zkysimon/RustMaid) · [GitHub Releases](https://github.com/zkysimon/RustMaid/releases)

升级时将各归档解压到新的版本目录，让 `bin/rustmaid` 使用原实例的 `--root`。自定义启动命令或 `PAGERMAID_BIN` 若指向旧主程序，请改为新文件的路径。现有 `PAGERMAID_*` 环境变量继续生效。先在停机备份的副本上运行 `apt status` 和回放，核对注册和行为，再切换服务路径。若升级涉及数据库或会话格式变更，回退时用旧程序打开升级前的备份。容器部署在宿主机拉取目标标签，用同一组 Compose 文件重建服务并挂载原数据卷。[Docker 固定版本与回退示例](utils/docker.md#切换兼容版与回退)
