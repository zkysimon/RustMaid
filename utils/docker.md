# 使用 Docker 运行 RustMaid

在源码目录中使用支持 BuildKit 的 Docker Engine 和 Docker Compose v2。Debian 与 Alpine 的默认目标 `runtime` 运行 Rust 主程序，包含已编译的 ping 原生插件。要加载历史插件，将构建目标设为 `legacy`，构建过程会额外加入匹配的 CPython、工作进程和固定版本的 SDK wheel。

## 首次启动

以下命令用于 Linux。将运行容器的 UID/GID 设为宿主机上拥有实例数据的用户。模板默认使用 10001:10001。Compose 服务键沿用 `pagermaid`，已有部署可以使用原来的项目、卷和覆盖文件。该服务运行的主程序是 `rustmaid`。在新部署中执行

```sh
export PAGERMAID_INSTANCE_DIR="$PWD/instance"
(umask 077; mkdir -p "$PAGERMAID_INSTANCE_DIR")
cp -n docker-compose.gen.yml docker-compose.yml
export PAGERMAID_UID="$(id -u)" PAGERMAID_GID="$(id -g)"
docker compose build pagermaid
docker compose run --rm --no-deps pagermaid init
docker compose run --rm --no-deps pagermaid plugin install /opt/rustmaid/examples/ping
docker compose run --rm --no-deps pagermaid plugins
```

在实例目录的 `data/config.yml` 中填写 Telegram API 凭据，或通过 `API_ID` 和 `API_HASH` 传入。旧会话字符串使用 `STRING_SESSION`。先在前台授权，完成后按 Ctrl+C 退出，再启动后台服务。

```sh
docker compose run --rm --no-deps --service-ports pagermaid run
docker compose up -d --no-build pagermaid
docker compose exec pagermaid rustmaid --version
docker compose logs -f pagermaid
```

将 `PAGERMAID_INSTANCE_DIR`、`PAGERMAID_UID`、`PAGERMAID_GID` 等长期选项写入 Compose 项目 `.env`。需要 Web 管理时，启用 `WEB_ENABLE` 并设置私有 `WEB_SECRET_KEY`，取消模板中的回环端口映射注释。要在网页上完成账号授权，还需启用 `WEB_LOGIN`。新模板的默认容器名和主机名为 `rustmaid`。已有部署继续使用原来的 `docker-compose.yml`。若直接使用 `docker-compose.gen.yml` 且依赖原默认容器名，在 `.env` 中设置 `PAGERMAID_CONTAINER=pagermaid`。同机多实例使用独立数据目录、`COMPOSE_PROJECT_NAME` 和 `PAGERMAID_CONTAINER`。

## 镜像选项

模板把本地构建的镜像标记为 `rustmaid-local:<Compose 项目名>`。

| Compose 构建变量 | 默认值 | 可选值 |
| --- | --- | --- |
| `PAGERMAID_DOCKERFILE` | `Dockerfile`（Debian/glibc） | `Dockerfile.alpine`（Alpine/musl） |
| `PAGERMAID_IMAGE_TARGET` | `runtime` | `legacy` |

例如，选择 Alpine 兼容镜像后按同一项目重建。镜像中已准备好 `VIRTUAL_ENV=/opt/rustmaid/venv`。个别插件需要的额外包或系统工具可以装入基于该兼容镜像的自定义镜像。已有 `requirements2.txt` 的部署可在派生镜像的构建步骤中用 `/opt/rustmaid/venv/bin/python -m pip install -r /path/to/requirements2.txt` 安装。

```sh
export PAGERMAID_DOCKERFILE=Dockerfile.alpine PAGERMAID_IMAGE_TARGET=legacy
docker compose up -d --build pagermaid
```

镜像的程序和示例位于 `/opt/rustmaid/`。镜像保留了指向该目录的 `/opt/pagermaid` 链接，以兼容已配置的工作进程和虚拟环境路径。将一个完整的宿主机实例目录挂到 `/pagermaid/workdir`，默认使用 `./instance`。该目录保存所有进程共用的实例锁和恢复状态，子目录 `data/` 保存配置、会话和存储，`plugins/` 保存用户插件。在运行中由 Web 或命令管理插件时，变更写入这些卷。当现有数据已是同一个目录下的 `data/` 和 `plugins/` 时，可把 `PAGERMAID_INSTANCE_DIR` 指向这个父目录。旧 Compose 文件若分别绑定了两个其他位置，请保留那些挂载，再给 `/pagermaid/workdir` 本身增加一个可写的持久目录。迁移菜单会给旧模板补上该挂载，并沿用原有的子目录绑定和所有者。在确认绑定的数据完整前保留旧容器和备份。

## 更新和迁移

使用同一个 Compose 项目执行 `docker compose up -d --build pagermaid` 会从当前源码重建并保留数据卷。若源码和实例分开，使用更新覆盖文件指定**构建上下文**。

```sh
export PAGERMAID_SOURCE_DIR=/srv/rustmaid/source
docker compose -f docker-compose.yml -f docker-compose.update.yml up -d --build pagermaid
```

`bash utils/docker.sh` 提供原有的启停、重建和迁移菜单。迁移从已停下的容器导出到新的宿主机目录，保存 `docker-compose.storage.yml`。之后手动执行 Compose 命令时，继续传入该覆盖文件。

```sh
docker compose -f docker-compose.yml -f docker-compose.storage.yml up -d --build pagermaid
```

从早期安装迁移时，请先核对旧容器实际挂载的卷和工作目录，保留原会话、插件以及 SQLite 附属文件。旧镜像中的 Python 解释器、扩展及虚拟环境与新兼容包分别安装。[安装、兼容环境与回退](../INSTALL.md)
