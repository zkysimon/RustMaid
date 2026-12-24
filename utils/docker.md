# 使用 Docker 运行 RustMaid

官方镜像使用同一个 GHCR 仓库 `ghcr.io/zkysimon/rustmaid`。GitHub Actions 在 Linux amd64 和 arm64 上分别构建并运行验证，发布成功后，Docker 会按宿主机架构选择镜像。公开标签可匿名拉取，部署机只需 Docker Engine 和 Docker Compose v2。可用标签以 GitHub Packages 和镜像工作流的发布摘要为准。[镜像标签](https://github.com/zkysimon/RustMaid/pkgs/container/rustmaid) · [镜像工作流](https://github.com/zkysimon/RustMaid/actions/workflows/images.yml)

新版每种架构只构建**一份镜像**，含 Rust 主程序、CPython、Python 工作进程、Pyrogram 和 Telethon。默认 `latest` 跟随构建成功的主分支；要固定版本就用已发布的版本号。历史 `legacy` 和新版的 `版本号-legacy` 作为兼容标签，指向对应的**同一镜像摘要**。以前发布的固定标签不变，仍是当时的两种镜像。版本号含 `+` 时，镜像标签用 `_` 代替。

## 自动准备 Docker

一键安装和源码菜单的安装选项会先检查当前 Docker 连接及 `docker compose`。已有可用环境会直接复用。缺少引擎时，脚本会先完整下载 [Docker 官方安装脚本](https://get.docker.com)，再以管理员权限执行。支持的发行版和安装的软件包由官方脚本决定。若仍缺少 Compose 插件，会按架构下载 Docker 官方 Compose v5.8.1，校验固定 SHA-256 后安装。

在 systemd 上首次安装引擎后，脚本会依次运行 `systemctl enable docker` 和 `systemctl start docker`。已有引擎停止时仅尝试启动，保留原开机启动设置。无 systemd 时尝试 OpenRC 或 `service`。在 WSL 2 中可复用 Docker Desktop 集成。远程 Docker 上下文不可用时，脚本保留原设置并提示检查连接。

非 root 用户可能需要输入 `sudo` 密码。脚本按需提升软件安装、服务管理和 Docker 命令的权限，保留当前用户对实例目录的所有权，不会自动把用户加入 `docker` 组。

## 首次启动

使用 [Docker 一键安装](../README.md#docker-安装推荐) 时，选择父目录后在其下新建 `rustmaid/`，其中包含 Compose 文件、管理菜单和 `instance/`。也可在源码目录运行 `bash utils/docker.sh` 并选择 `1`。源码菜单首次创建 Compose 项目时，将你选择的 `父目录/rustmaid` 直接作为实例目录，挂载路径记在源码目录的 `.env` 中。已指定 `RUSTMAID_INSTANCE_DIR` 或已有项目时沿用原路径。

选择迁移后，菜单会自动识别正在运行的本机 PagerMaid 容器及 systemd 服务。多个实例可按编号选择。菜单会在镜像准备完毕后停止选中的旧实例，只在导入期间以只读方式挂载旧目录。未找到可用实例时，请停止旧服务并提供宿主机上的实例根目录。仅存在于容器内部、没有可读宿主机挂载的文件需要先导出。常驻服务只使用新实例卷。[迁移范围与注意事项](../INSTALL.md#从本机-pagermaid-迁移)

以下命令在 Linux 主机上一个新的空目录中执行。下载 Compose 模板，创建仅允许当前账号访问的实例目录，并在 `.env` 中记录其所有者。已有源码检出的用户也可用 `cp -n docker-compose.gen.yml docker-compose.yml` 取得同一份模板。

```sh
curl -fsSLo docker-compose.yml https://raw.githubusercontent.com/zkysimon/RustMaid/main/docker-compose.gen.yml
mkdir -m 700 instance
(umask 077; printf 'RUSTMAID_UID=%s\nRUSTMAID_GID=%s\nRUSTMAID_IMAGE_TAG=latest\n' "$(id -u)" "$(id -g)" > .env)
docker compose pull && docker compose run --rm --no-deps --pull never rustmaid init
```

直接使用 Compose 时，全新安装在终端选择语言、输入 [Telegram 应用的 api_id 和 api_hash](https://my.telegram.org/apps)，并选择是否启用 Web 面板。若要迁移，请将上面的 `docker compose run` 换为以下命令，按实际情况替换旧目录路径。

```sh
docker compose run --rm --no-deps --pull never -v "$HOME/pagermaid:/run/rustmaid-import:ro" rustmaid init --migrate-from /run/rustmaid-import
```

应用密钥和面板密钥不会回显。扫码登录时，打开手机 Telegram 的「设置 → 设备 → 连接桌面设备」扫描终端中的二维码。也可选择手机号码登录并输入验证码。账号开启两步验证时再按提示输入密码。

授权完成后，`init` 自动退出，下一次启动复用同一实例卷中的会话。如果是从源码目录使用 `bash utils/docker.sh` 选择 `1`，脚本会自动完成以下启动步骤。如果在授权中断后重试，仍可再次执行 `init` 或重新选择安装。

```sh
docker compose up -d --no-build
docker compose logs -f rustmaid
```

在向导中设置至少 32 字节的 Web 访问密钥即可启用管理面板。回车跳过则保持关闭。新模板只在宿主机回环地址发布端口，默认地址为 [http://127.0.0.1:3333/admin](http://127.0.0.1:3333/admin)。即使未启用面板，模板也会预留端口。多实例可分别设置 `WEB_PORT`、`COMPOSE_PROJECT_NAME`、`RUSTMAID_CONTAINER` 和 `RUSTMAID_INSTANCE_DIR`。已有部署沿用原端口配置。需要使用网页授权时，启用 `WEB_LOGIN` 和 `WEB_ENABLE` 并设置私有 `WEB_SECRET_KEY`，启动服务后在面板中完成授权。

### 自动部署

在部署环境设置 `API_ID`、`API_HASH` 和已有的 `STRING_SESSION`，再运行下列命令。环境变量中的密钥不会被写入配置文件。语言可指定 `zh-cn`、`zh-tw`、`en` 或 `ja`。`PGM_LANGUAGE` 可指定首次语言，并在运行时优先于配置文件。

```sh
docker compose run --rm --no-deps -T rustmaid init --non-interactive --language en
docker compose up -d --no-build
```

## 在容器内更新应用

新版官方镜像中，由账号本人发送 `-update`（按需替换前缀）。RustMaid 下载当前架构的一份完整归档，包括主程序、Python worker 和 SDK。校验并试启动成功后才切换，运行账号就绪才确认；失败时保留或恢复之前的版本。不需要 root、Docker socket 或宿主机 Docker 权限。

它更新**应用**，不更新镜像或系统库。镜像里的 `/opt/rustmaid` 保持只读，已验证的版本放在实例的 `.rustmaid-releases/` 下。实例挂载必须允许容器账号写入并执行程序，不能使用 `noexec`；不要放宽为所有人可写。同一基础镜像提交、同一架构重建后会继续使用选定的应用版本；拉取新的基础镜像提交时，从新镜像自带的程序启动，不沿用旧镜像选择的程序，不动账号数据。

**alpha.3 及更早的版本需要一次宿主机迁移**：保留原服务名、项目名、环境变量和实例挂载。跟随 `latest` 或 `legacy` 的无需改标签；固定了旧标签的需先改为统一发布后的版本或 `latest`。在原 Compose 项目执行 `docker compose pull && docker compose up -d --no-build`。旧更新器只认拆分归档，`-update` 无法替代这一步。仅挂载 `data/`、`plugins/` 的实例应按下文持久化整个实例根目录，否则重建后会丢失应用更新缓存。

CLI 等价命令是 `docker compose exec rustmaid rustmaid update`，回退应用用 `docker compose exec rustmaid rustmaid update --rollback`。只更新插件用 `-apt update`。需更新 Python 解释器、系统库、镜像本身，或者使用 Alpine / 自行构建镜像时，仍在宿主机更新镜像。

## 固定版本与回退

在原 Compose 项目的 `.env` 中把 `RUSTMAID_IMAGE_TAG` 改成已发布的固定标签，或用 `latest` 跟随更新。原来用 `legacy` 的实例仍然有效。保持原有的 Compose 配置文件组合，执行：

```sh
docker compose pull && docker compose up -d --no-build
```

升级前记下原固定标签、服务配置和卷。如果原镜像是 alpha.3 或更早的兼容版，旧固定标签带 `-legacy`；回滚时照原样填写。若数据格式不兼容，停服后用相应旧版的数据备份恢复。镜像标签描述基础镜像版本，不一定等于通过 `-update` 选择的应用版本。

## 现有部署与数据迁移

新部署只挂载一次实例目录。新项目的程序位于 `/opt/rustmaid/`，完整实例目录挂载到 `/rustmaid/workdir`，宿主机默认来源为 `./instance`。容器的默认工作目录就是实例根目录。若自定义容器内的根目录，请同时调整挂载目标。主程序依次使用显式 `--root`、容器环境中的 `RUSTMAID_ROOT`、历史根目录变量、当前工作目录。实例根目录保存共享的写锁与恢复状态，`data/` 保存配置、会话和数据库，`plugins/` 保存用户插件。模板默认 UID/GID 为 `10001:10001`。已有部署应沿用数据所有者。旧实例的 `data/` 和 `plugins/` 若同属一个父目录，可将 `RUSTMAID_INSTANCE_DIR` 指向该目录。

旧项目应保留原 Compose 文件、项目名、服务键、容器名、端口和卷。源码检出中的 `bash utils/docker.sh` 会识别主文件定义的 `rustmaid` 或历史 `pagermaid` 服务，沿用该服务的配置。若主文件同时定义两者，菜单优先管理 `rustmaid`。旧服务的 `/pagermaid/workdir` 挂载和 `/opt/pagermaid` 程序路径继续兼容。菜单统一读取旧 `PAGERMAID_*` 部署变量，同名的新 `RUSTMAID_*` 设置优先。直接操作旧项目时，可用 `docker compose config --services` 确认服务名，把示例中的服务参数换为原名。迁移源码构建时，旧项目请通过菜单启用附带的 `docker-compose.update.yml`，菜单会在临时文件中把覆盖项对准原服务。

已有本地构建、自定义 Dockerfile 或外部镜像的实例，若要切到官方镜像，仅修改原服务的 `image`，并移除该服务的 `build` 和 `pull_policy: never`。同时从 `COMPOSE_FILE` 移除源码构建覆盖，检查自定义覆盖文件，并从项目环境移除两套命名前缀下的源码构建变量（`DOCKERFILE`、`IMAGE_TARGET`、`SOURCE_DIR`）。下行是原服务的一个字段。

```yaml
    image: ghcr.io/zkysimon/rustmaid:${RUSTMAID_IMAGE_TAG:-latest}
```

旧配置若分别绑定 `data/` 和 `plugins/`，保留它们原来的来源和目标，在同一个容器内父目录增加可写的持久挂载。变更前先核对旧容器实际挂载，停机备份会话、SQLite 的 WAL/SHM 文件和自定义配置。旧容器中的 Python 扩展、虚拟环境及插件额外依赖请按新兼容环境重新准备。[旧实例导入与回退](../INSTALL.md#迁移更新与回退)

菜单支持安装、启停、更新和数据迁移，保留原项目选择的覆盖文件。新部署默认拉取官方镜像。已有服务声明 `build` 时，继续使用该构建配置。旧菜单原先构建的本地镜像也会沿用源码构建方式。迁移会停下原容器，将数据复制到容器运行账号可写的宿主机目录，再用原镜像和新挂载恢复原先的运行或停止状态。要保留实例根目录的其他文件，选择“持久化整个工作目录”。

迁移后的手动 Compose 操作须一直包含生成的 `docker-compose.storage.yml`。例如，一个只有主文件和存储覆盖文件的 Linux 镜像部署可执行以下命令。另有 `docker-compose.override.yml` 或自定义文件时，把它们按原顺序列在存储覆盖文件之前，并将最终的 `COMPOSE_FILE` 写入 `.env`。

```sh
export COMPOSE_FILE=docker-compose.yml:docker-compose.storage.yml
docker compose pull && docker compose up -d --no-build
```

## 显式从 Debian 或 Alpine 源码构建

需要自行修改 Dockerfile 时，可在构建机或自定义 GitHub Actions 作业中选择 `docker-compose.update.yml`。它为 `rustmaid` 使用项目专属的本地标签 `rustmaid-local:<Compose 项目名>` 和 `pull_policy: never`。现有实例若直接引用仓库里的旧模板，应在更新检出前用 `cp -n docker-compose.gen.yml docker-compose.yml` 保存旧定义，之后从原目录使用菜单，保留原服务和卷。使用新模板开展源码构建的脚本要显式加上源码覆盖文件。单独传 `--build` 不会为镜像服务选择 Dockerfile。已经保存了 `build` 配置的旧项目可以继续使用自己的文件。

| 源码构建变量 | 默认值 | 其他选择 |
| --- | --- | --- |
| `RUSTMAID_SOURCE_DIR` | `.`（当前项目目录） | 源码检出的宿主机路径 |
| `RUSTMAID_DOCKERFILE` | `Dockerfile`（Debian/glibc） | `Dockerfile.alpine`（Alpine/musl）或自定义 Dockerfile |
| `RUSTMAID_IMAGE_TARGET` | `runtime`（完整镜像） | 仅自定义 Dockerfile 可指定自己的阶段 |

仓库的 Debian 和 Alpine Dockerfile 均只有一个最终目标 `runtime`。旧自定义 Compose 文件若直接指定 `build.target: core` 或 `legacy`，请改为 `runtime`，不必改变原始服务或挂载。以下示例在源码检出中构建 Alpine 镜像；默认 Dockerfile 使用 Debian。源码与 Compose 项目分开时，将 `RUSTMAID_SOURCE_DIR` 设为实际源码目录。

```sh
export RUSTMAID_DOCKERFILE=Dockerfile.alpine
docker compose -f docker-compose.gen.yml -f docker-compose.update.yml build rustmaid
```

自行选择源码部署时，构建和启动应使用同一组文件。在使用新服务键的实例目录中可将 `COMPOSE_FILE=docker-compose.yml:docker-compose.update.yml` 保存到 `.env`，有额外覆盖文件时按原顺序追加。已生成的本地镜像用 `docker compose up -d --no-build --pull never` 启动。菜单会应用显式设置的构建变量，保留 Compose 文件中的其他构建参数。对仅配置了镜像的服务，菜单检测到旧的源码构建变量时，也会启用源码覆盖文件并提示。

## 兼容插件的额外依赖

镜像内置 venv 原本就由 pip 提前编译，无需再安装 SDK 缓存 wheel。使用 `-update` 换到带该 wheel 的新发布版后，由更新器统一校验并安装只读缓存。已有版本、会话和插件不会被重新编译。

官方镜像及 Debian、Alpine 源码镜像的 SDK 位于只读的 `/opt/rustmaid/venv`。插件调用 `pip_install`、`pip install` 或 `python -m pip install` 时，worker 默认将额外的 Python 包安装在当前实例的 `.rustmaid-python/<gnu 或 musl>/<CPython 缓存标签>-<平台>/`。同一实例重建容器后可以继续导入这些包。嵌入解释器和使用同一 Python 的子进程优先导入发行层、部署 SDK 和标准库。

worker 启动期限为 30 秒。缺包需要联网下载或编译时，可在停机期间沿用原服务的普通 UID 和实例挂载预装。以下示例使用默认实例根目录，将最后的包名替换为插件要求的包或 `-r 实例内的依赖文件`。服务使用自定义 `--root` 时，在 `compose run` 的选项中加上 `-w 容器内的实例根目录`。

```sh
docker compose stop rustmaid
docker compose run --rm --no-deps --entrypoint sh rustmaid -ec \
  'exec python -m pip install --target "${PIP_TARGET:-$RUSTMAID_LEGACY_DEPS/$(tr " " - </opt/rustmaid/legacy/PYTHON-ABI.txt)}" "$@"' sh redis==7.4.1
docker compose start rustmaid
```

`RUSTMAID_LEGACY_DEPS` 指定存放各 ABI 子目录的基目录，相对路径以 worker 的实例根目录为准，设为空可关闭镜像默认值。显式 `PIP_TARGET` 直接指定安装和导入目录。非容器部署可按需设置其中一个变量。插件需要的系统程序和动态库可在派生镜像的构建阶段安装。

## 旧版兼容镜像缺少 Pillow 时

已部署的官方 CPython 3.10 legacy 镜像可以用原服务账号把 Pillow 安装到实例的持久卷。示例使用服务名 `rustmaid`，以及容器内已挂载的实例目录 `/rustmaid/workdir`。旧项目请换成原服务名和实际挂载目录。

```sh
docker compose stop rustmaid
docker compose run --rm --no-deps --pull never --entrypoint /opt/rustmaid/venv/bin/python rustmaid \
  -I -m pip install --no-cache-dir --only-binary=:all: --no-deps \
  --target /rustmaid/workdir/.pillow-12.3.0-cp310 Pillow==12.3.0
```

把 `PYTHONPATH=/rustmaid/workdir/.pillow-12.3.0-cp310` 加入原服务的 `environment`（已有 `PYTHONPATH` 时，将该目录追加到原路径列表），再执行 `docker compose up -d --no-build --pull never rustmaid`。换用内置 Pillow 的正式镜像时，从服务的 `PYTHONPATH` 中移除临时路径。

若已从日志定位到触发安装的插件，也可在停机时临时停用它，再启动原服务。将实例 `plugins/` 中对应的 `name.py` 改名为 `name.py.disabled`，包目录 `name/` 则改为 `name.disabled/`。更新镜像后可在停机时改回原名。
