# 使用 Docker 运行 RustMaid

官方镜像使用同一个 GHCR 仓库 `ghcr.io/zkysimon/rustmaid`。GitHub Actions 在 Linux amd64 和 arm64 上分别构建并运行验证，发布成功后，Docker 会按宿主机架构选择镜像。公开标签可匿名拉取，部署机只需 Docker Engine 和 Docker Compose v2。可用标签以 GitHub Packages 和镜像工作流的发布摘要为准。[镜像标签](https://github.com/zkysimon/RustMaid/pkgs/container/rustmaid) · [镜像工作流](https://github.com/zkysimon/RustMaid/actions/workflows/images.yml)

| 使用场景 | Rust 原生核心和 Wasm 插件 | 原生核心及两套历史插件（PagerMaid-Pyro、PagerMaid-Modify） |
| --- | --- | --- |
| 跟随成功发布的 `main` | `latest`（默认） | `legacy` |
| 固定到一次 `main` 预发布 | `v2.0.0-alpha.3` | `v2.0.0-alpha.3-legacy` |
| 固定到一个已发布的 `v*` 版本 | `vX.Y.Z` | `vX.Y.Z-legacy` |

较早发布的固定镜像使用 `build-<12sha>` 和 `build-<12sha>-legacy`，其中 `<12sha>` 是当时的提交号前 12 位。版本号含 `+` 时，镜像标签用 `_` 代替。兼容镜像包含匹配的 CPython、`pagermaid-legacy-host`、Pyrogram 和 Telethon。第三方插件特有的依赖仍按插件说明安装。

## 首次启动

以下命令在 Linux 主机上一个新的空目录中执行。下载 Compose 模板，创建仅允许当前账号访问的实例目录，并在 `.env` 中记录其所有者。已有源码检出的用户也可用 `cp -n docker-compose.gen.yml docker-compose.yml` 取得同一份模板。

```sh
curl -fsSLo docker-compose.yml https://raw.githubusercontent.com/zkysimon/RustMaid/main/docker-compose.gen.yml
mkdir -m 700 instance
(umask 077; printf 'RUSTMAID_UID=%s\nRUSTMAID_GID=%s\nRUSTMAID_IMAGE_TAG=latest\n' "$(id -u)" "$(id -g)" > .env)
docker compose pull && docker compose run --rm --no-deps --pull never rustmaid init
```

在 `instance/data/config.yml` 中填写 Telegram 的 `api_id` 和 `api_hash`，也可通过 `API_ID`、`API_HASH` 传入。旧会话字符串可使用 `STRING_SESSION`。首次登录在前台按提示授权，完成后按 Ctrl+C 停止该进程，再启动后台服务。同一个实例只能由一个主进程写入。[申请 Telegram API 凭据](https://my.telegram.org/apps)

```sh
docker compose run --rm --no-deps --service-ports rustmaid run
```

```sh
docker compose pull && docker compose up -d --no-build
docker compose logs -f rustmaid
```

需要 Web 管理时，在 `.env` 中启用 `WEB_ENABLE`、设置私有 `WEB_SECRET_KEY`，并在 Compose 文件中启用回环端口映射。通过网页授权还需启用 `WEB_LOGIN`。新容器默认名为 `rustmaid`，服务键为 `rustmaid`。同机多实例应分别设置 `COMPOSE_PROJECT_NAME`、`RUSTMAID_CONTAINER` 和 `RUSTMAID_INSTANCE_DIR`。

## 在容器内更新应用

使用官方 `latest`（Core）或 `legacy` 镜像，账号本人在 Telegram 发送 `-update`（若改过前缀则替换它）。RustMaid 从本仓库最新已发布的 Release（包括 `main` 的版本号预发布）获取当前 Linux 架构的 Core；Legacy 还会验证同一提交的 worker 和配套 Python 依赖。更新器在下载、校验和试启动成功后才切换，运行中的账号就绪才确认；切换失败时保留或恢复之前的版本。不需要 root、Docker socket 或宿主机 Docker 权限。

它更新**应用**，不是更新镜像或系统库。镜像里的 `/opt/rustmaid` 保持只读，已验证的版本放在实例的 `.rustmaid-releases/` 下，与数据和插件分开。实例挂载必须允许容器账号写入并执行程序，不能使用 `noexec`；不要放宽为所有人可写。保留完整实例挂载，以同一架构、同一个基础镜像和同一版本类型重建后继续使用已选版本；换成其他镜像提交或切换 Core / Legacy，则从该镜像自带的程序开始。旧镜像没有此功能：保持原服务名、环境变量和挂载，先在原 Compose 项目执行一次 `docker compose pull && docker compose up -d --no-build` 换到含此功能的镜像（固定标签需要先换到新版）。仅挂载 `data/` 和 `plugins/` 的旧部署应持久化整个实例目录，否则重建会丢失应用更新缓存。

CLI 等价命令是 `docker compose exec rustmaid rustmaid update`，回退应用用 `docker compose exec rustmaid rustmaid update --rollback`。只更新插件用 `-apt update`。需更新 Python 解释器、系统库、镜像本身，或者使用 Alpine / 自行构建镜像时，仍在宿主机更新镜像。

## 切换兼容版与回退

切换镜像版本或类型由宿主机完成。下列命令适用于官方镜像模板。已有存储或自定义覆盖文件的项目须先选好原来的文件组合。记下当前固定标签，并在停机时备份整个实例。下面的命令从项目当前的官方容器读取发行标签，已停止的容器也可以读取。若当前使用兼容版，在输出后加上 `-legacy` 即为该版的固定镜像标签。

```sh
docker inspect --format '{{index .Config.Labels "org.opencontainers.image.version"}}' "$(docker compose ps -aq rustmaid)" | tr '+' '_'
```

切换到兼容版时，在项目目录执行以下命令。拉取成功后 Compose 会用所选镜像重建服务，挂载的账号、会话和插件继续使用。

```sh
export RUSTMAID_IMAGE_TAG=legacy
docker compose pull && docker compose up -d --no-build
```

回退到之前的固定版本时，粘贴上面记录的完整镜像标签。比如从兼容版回退到较早的兼容版时，选择该次发布的版本标签加 `-legacy`。若数据格式发生变化，先停止服务，恢复该版本的停机备份后再启动。

```bash
read -r -p '升级前的固定镜像标签：' previous_tag
export RUSTMAID_IMAGE_TAG="${previous_tag:?请输入固定镜像标签}" &&
    docker compose pull && docker compose up -d --no-build
```

上面的 `export` 在当前终端生效。将最终选定的 `RUSTMAID_IMAGE_TAG=...` 写回项目 `.env` 的同名行，后续更新便会沿用它。切回跟随原生核心的渠道时使用 `latest`。只更新插件时，在 Telegram 中使用 `-apt update`。

## 现有部署与数据迁移

新部署只挂载一次实例目录。新项目的程序和示例位于 `/opt/rustmaid/`，完整实例目录挂载到 `/rustmaid/workdir`，宿主机默认来源为 `./instance`。容器的默认工作目录就是实例根目录。若自定义容器内的根目录，请同时调整挂载目标。主程序依次使用显式 `--root`、容器环境中的 `RUSTMAID_ROOT`、历史根目录变量、当前工作目录。实例根目录保存共享的写锁与恢复状态，`data/` 保存配置、会话和数据库，`plugins/` 保存用户插件。模板默认 UID/GID 为 `10001:10001`。已有部署应沿用数据所有者。旧实例的 `data/` 和 `plugins/` 若同属一个父目录，可将 `RUSTMAID_INSTANCE_DIR` 指向该目录。

旧项目应保留原 Compose 文件、项目名、服务键、容器名、端口和卷。源码检出中的 `bash utils/docker.sh` 会识别主文件定义的 `rustmaid` 或历史 `pagermaid` 服务，沿用该服务的配置。若主文件同时定义两者，菜单优先管理 `rustmaid`。旧服务的 `/pagermaid/workdir` 挂载和 `/opt/pagermaid` 程序路径继续兼容。菜单统一读取旧 `PAGERMAID_*` 部署变量，同名的新 `RUSTMAID_*` 设置优先。直接操作旧项目时，可用 `docker compose config --services` 确认服务名，把示例中的服务参数换为原名。迁移源码构建时，旧项目请通过菜单启用附带的 `docker-compose.update.yml`，菜单会在临时文件中把覆盖项对准原服务。

已有本地构建、自定义 Dockerfile 或外部镜像的实例，若要切到官方镜像，仅修改原服务的 `image`，并移除该服务的 `build` 和 `pull_policy: never`。同时从 `COMPOSE_FILE` 移除源码构建覆盖，检查自定义覆盖文件，并从项目环境移除两套命名前缀下的源码构建变量（`DOCKERFILE`、`IMAGE_TARGET`、`SOURCE_DIR`）。有历史插件时先在 `.env` 设定 `RUSTMAID_IMAGE_TAG=legacy`。下行是原服务的一个字段。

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
| `RUSTMAID_IMAGE_TARGET` | `runtime`（原生核心） | `legacy`（含两套历史插件运行环境） |

以下示例在源码检出中显式构建 Alpine 兼容版。Debian 原生版使用同一命令，保留两个构建变量的默认值即可。源码与 Compose 项目分开时，将 `RUSTMAID_SOURCE_DIR` 设为实际源码目录。

```sh
export RUSTMAID_DOCKERFILE=Dockerfile.alpine RUSTMAID_IMAGE_TARGET=legacy
docker compose -f docker-compose.gen.yml -f docker-compose.update.yml build rustmaid
```

自行选择源码部署时，构建和启动应使用同一组文件。在使用新服务键的实例目录中可将 `COMPOSE_FILE=docker-compose.yml:docker-compose.update.yml` 保存到 `.env`，有额外覆盖文件时按原顺序追加。已生成的本地镜像用 `docker compose up -d --no-build --pull never` 启动。菜单会应用显式设置的构建变量，保留 Compose 文件中的其他构建参数。对仅配置了镜像的服务，菜单检测到旧的源码构建变量时，也会启用源码覆盖文件并提示。

## 兼容插件的额外依赖

镜像内置 venv 原本就由 pip 提前编译，无需再安装 SDK 缓存 wheel。使用 `-update` 换到带该 wheel 的新发布版后，由更新器统一校验并安装只读缓存。已有版本、会话和插件不会被重新编译。

官方 legacy 镜像及 Debian、Alpine 源码兼容镜像的 SDK 位于只读的 `/opt/rustmaid/venv`。插件调用 `pip_install`、`pip install` 或 `python -m pip install` 时，worker 默认将额外的 Python 包安装在当前实例的 `.rustmaid-python/<gnu 或 musl>/<CPython 缓存标签>-<平台>/`。同一实例重建容器后可以继续导入这些包。嵌入解释器和使用同一 Python 的子进程优先导入发行层、部署 SDK 和标准库。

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
