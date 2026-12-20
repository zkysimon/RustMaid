# Docker 部署 PagerMaid

在 PagerMaid 源码根目录或完整发布目录中执行以下命令。Debian 和 Alpine 镜像都从当前目录读取相同的源码和 `uv.lock`，使用镜像内的 CPython 构建本机扩展。每个服务运行一个 `python -m pagermaid` 进程。

## 首次安装

以下命令适用于新部署。如果已有 Compose 配置只引用旧项目的远程镜像，可以运行 `bash utils/docker.sh` 并选择“重新构建并部署”。菜单会沿用现有的卷、端口和环境变量，并叠加当前目录的本地镜像构建。手动迁移时，先将旧配置中的 `image` 替换为模板里的 `build` 配置，再执行 Compose 命令。

```sh
mkdir -p data plugins
cp -n docker-compose.gen.yml docker-compose.yml
docker compose build pagermaid
docker compose run --rm --service-ports pagermaid
```

完成前台 Telegram 授权并按 Ctrl+C 退出，即可启动后台服务并查看日志。

```sh
docker compose up -d pagermaid
docker compose logs -f pagermaid
```

使用 Alpine 时，在 Compose 项目的 `.env` 中设置 `PAGERMAID_DOCKERFILE=Dockerfile.alpine` 后重新构建。直接使用 Docker CLI 时可使用相同的挂载和本地镜像。

```sh
docker build -t pagermaid-local:release .
docker run -dit --restart=always --name pagermaid \
  -v "$PWD/data:/pagermaid/workdir/data" \
  -v "$PWD/plugins:/pagermaid/workdir/plugins" pagermaid-local:release
docker attach pagermaid
```

完成前台授权后依次按 Ctrl+P、Ctrl+Q 可离开终端。已有会话的实例可以直接使用 `docker compose up -d --build pagermaid`。

## 配置和持久化

- `data/` 保存账号、数据库和配置，`plugins/` 保存已安装插件。迁移旧实例前先停止旧进程。旧会话、数据库以及 SQLite 的附属文件要一起保留。旧根目录下的 `config.yml`、`pagermaid.session` 需随数据放入新实例绑定的 `data/`。
- 使用环境变量登录时，把原实例的 `API_ID`、`API_HASH`、`STRING_SESSION` 放入 Compose 环境。已有 systemd `config.env` 的部署可用 `docker compose --env-file config.env up -d --build pagermaid`。不同服务使用各自的账号数据和容器名，模板支持 `PAGERMAID_CONTAINER`。
- 需要 Web 管理时，设置 `WEB_ENABLE=true` 和私有的 `WEB_SECRET_KEY`，并启用模板里的回环端口映射。容器监听地址默认是 `0.0.0.0`。网页登录可启用 `WEB_LOGIN=true`。
- 插件依赖可以写入 `data/requirements2.txt`，由启动脚本安装到容器的运行环境中。依赖 Redis 的插件可在该文件里单独写一行 `-r ../requirements-legacy-redis.txt`。使用旧的根目录 `requirements2.txt` 或自定义 `languages/custom.yml` 时，启用模板中的对应挂载。
- 镜像提供 UID/GID 10001 的 `pagermaid` 用户。若设置 Compose 的 `user: "10001:10001"`，请让其能够读写绑定的数据和插件目录。

## 更新

替换宿主机源码或取得新版本后，从同一目录运行 `docker compose up -d --build pagermaid`。Compose 用已有的账号数据和插件重建容器。

希望在聊天或 Web 管理中更新时，准备单独的 PagerMaid 源码目录，并保留镜像生成的发布清单。源码可以是带上游分支的专用 Git 检出，也可以是从本项目分发的源码解压出来的目录。该目录须包含 `build.py`、`native/`、`tools/`、`pagermaid/`、`pagermaid_compat/` 及其余发布资源。容器用户需要相应的源码、Git 元数据、构建缓存、发布目录和虚拟环境的写权限。

```sh
export PAGERMAID_SOURCE_DIR=/srv/pagermaid/source
docker compose -f docker-compose.yml -f docker-compose.update.yml up -d --build pagermaid
```

可将变量写入项目 `.env`。如希望菜单或默认的 `docker compose` 命令使用该挂载，且尚未配置 `docker-compose.override.yml`，可将 `docker-compose.update.yml` 复制为该文件。Docker CLI 部署则在原有 `docker run` 参数中加入 `--env PAGERMAID_SOURCE_DIR=/opt/pagermaid-source` 和 `--mount "type=bind,src=$PAGERMAID_SOURCE_DIR,dst=/opt/pagermaid-source"`。

更新会用容器解释器从指定源码重建当前发布目录并更新依赖。重启保留容器可写层。替换容器前，将镜像构建上下文同步为相同版本，再重新构建镜像。[更新和强制更新说明](../INSTALL.md#更新同一个实例)

## 管理现有容器

`bash utils/docker.sh` 提供构建、删除、启停和持久化迁移菜单。迁移会先停止运行中的实例，然后导出数据和插件，完成后切换绑定目录。完整模式还会导出旧容器的工作目录备查，并从宿主机的当前发布目录挂载应用源码。容器使用自己的解释器编译挂载源码中的本机扩展。

菜单会使用生成的 `docker-compose.storage.yml`。迁移后手动升级时，组合使用实际配置的 Compose 文件。下例包含存储覆盖文件。

```sh
docker compose -f docker-compose.yml -f docker-compose.storage.yml up -d --build pagermaid
```
