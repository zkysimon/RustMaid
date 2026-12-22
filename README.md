# RustMaid

RustMaid 在你的 Telegram 账号上运行插件。聊天命令使用实例的前缀和插件注册的名字。例如，发送 `,apt install ping` 安装示例，再发送 `,ping` 就会收到 `pong`。

官方 Docker 镜像面向 Linux amd64 和 arm64，部署机使用 Docker Compose 拉取。GitHub Actions 也为 Windows 和 Linux 的 x64、ARM64 构建并测试二进制安装包。`main` 的全部平台检查通过后，归档和 SHA-256 清单会发布到对应提交的预发行版。[下载安装包](https://github.com/zkysimon/RustMaid/releases) · [自动构建](https://github.com/zkysimon/RustMaid/actions/workflows/build.yml) · [升级已有实例](INSTALL.md#迁移更新与回退)

## 用 Docker 启动实例

默认镜像 `ghcr.io/zkysimon/rustmaid:latest` 运行 Rust 核心和 Wasm 插件。需要 PagerMaid-Pyro 或 PagerMaid-Modify 插件时，使用同仓库的 `:legacy`。两个标签跟随成功发布镜像的 `main` 构建。请从 Packages 确认所需标签已公开。公开镜像可匿名拉取。[镜像标签](https://github.com/zkysimon/RustMaid/pkgs/container/rustmaid)

在 Linux 主机上一个新的空目录中执行以下命令。模板将账号数据挂载在 `./instance`，容器进程使用该目录所有者的 UID 和 GID。

```sh
curl -fsSLo docker-compose.yml https://raw.githubusercontent.com/zkysimon/RustMaid/main/docker-compose.gen.yml
mkdir -m 700 instance
(umask 077; printf 'RUSTMAID_UID=%s\nRUSTMAID_GID=%s\nRUSTMAID_IMAGE_TAG=latest\n' "$(id -u)" "$(id -g)" > .env)
docker compose run --rm --no-deps rustmaid init
```

在 `instance/data/config.yml` 填写自己的 `api_id` 和 `api_hash`，或设置 `API_ID` 和 `API_HASH`。如需兼容版，将 `.env` 中的 `RUSTMAID_IMAGE_TAG` 改为 `legacy`。首次登录在前台按提示授权。

```sh
docker compose run --rm --no-deps rustmaid run
```

授权后按 Ctrl+C 停止前台进程，再启动后台服务。已有实例先停机备份，并沿用原项目和挂载。原来使用源码构建的项目可按迁移说明切换镜像来源。[旧实例迁移](utils/docker.md#现有部署与数据迁移)

```sh
docker compose pull && docker compose up -d --no-build
```

同一实例目录只允许一个 Rust 主进程持有写锁。离线管理命令在实例停止时执行，运行中的实例通过已授权的 Telegram 命令或 Web 界面管理。[Docker 部署、切换兼容版与回退](utils/docker.md) · [二进制安装与源码构建](INSTALL.md)

## 插件管理

在 Telegram 里，账号主人用 `apt` 管理全部插件。默认前缀为 `-`、`,` 和 `，`。以下命令都使用逗号。

| 想做什么 | 聊天命令示例 |
| --- | --- |
| 查看可用插件、搜索或查看详情 | `,apt list`、`,apt search ping`、`,apt show ping` |
| 安装插件 | `,apt install ping` |
| 查看已安装插件的状态 | `,apt status` |
| 暂停或恢复插件 | `,apt disable ping`、`,apt enable ping` |
| 更新一个插件或所有已安装的目录插件 | `,apt update ping`、`,apt update` |
| 移除插件 | `,apt remove ping` |
| 分享插件、导出重装命令 | `,apt upload ping`、`,apt export` |
| 重新加载插件 | `,apt reload` |
| 读写插件的设置 | `,apt setting reminders greeting`、`,apt setting reminders greeting 到时间了` |
| 添加软件源 | `,apt source add URL` |

服务停止时，Docker 实例可用 `docker compose run --rm --no-deps rustmaid apt status` 查看插件状态，也可将 `apt status` 换为安装命令。二进制安装可在终端使用以下命令，按名称或本地路径安装插件。

```sh
rustmaid --root ./instance apt install ping
rustmaid --root ./instance apt status
rustmaid --root ./instance apt install ./my-plugin
```

发送 `,prefix set .` 后，直接使用 `.ping`、`.help` 或 `.apt status`。同名命令只选一个处理器，已启用的 RustMaid 原生插件优先。停用示例 `ping` 后，同名内置命令会恢复响应。

## 更新 RustMaid

Docker 部署在原 Compose 项目目录执行 `docker compose pull && docker compose up -d --no-build`。固定版本可选择 `build-<12sha>`、`build-<12sha>-legacy` 或已发布的 `v*` 对应标签。[切换镜像与回退](utils/docker.md#切换兼容版与回退)

使用二进制发行包的部署可在 Telegram 中用自己的账号发送 `-update` 更新整套 RustMaid。更新器从本项目的 GitHub Releases 选择当前系统和架构的发行包，核对校验清单，再切换到新版本并重启。已经安装的兼容工作进程随主程序一起更新。实例的配置、账号会话和已安装插件保存在原处。只更新插件时，使用 `-apt update`。[安装与回退](INSTALL.md#迁移更新与回退)

## 开发与兼容

原生插件使用 Rust SDK 与 WIT v1。清单声明命令、订阅事件和宿主能力，同一组件能在所有支持的平台运行。[构建示例](examples/ping/README.md) · [插件接口](crates/plugin-sdk/wit/plugin.wit)

已有的 PagerMaid-Pyro 和 PagerMaid-Modify 插件也使用相同的 `apt` 操作。它们的代码需要可选的 `pagermaid-legacy-host` 和匹配架构的 CPython 环境。插件加载失败会出现在安装状态里。热重载先验证新注册，再替换运行中的注册表。[安装兼容环境](INSTALL.md) · [兼容性实测](docs/rust-compatibility.md)

## 日志

主程序把运行日志写入实例的 `data/pagermaid.log.txt`。账号本人在收藏夹执行 `,send_log` 时，只能取回筛选后的运行记录。旧实例的外部日志聊天设置不再用作目标。兼容层已移除 `attach_report()`，Sentry 和 Mixpanel 的旧配置也不会启用上报。自行安装的第三方插件仍由其作者决定如何使用网络。

## 离线验证

`replay` 将 JSON 行输入送入应用的插件路由，把产生的操作逐行写到标准输出。可用 `--responses` 指定预期调用和 Telegram 模拟返回值。输入、插件和数据目录均由调用方选择。

```sh
printf '%s\n' '{"id":1,"chat_id":101,"sender_id":101,"outgoing":true,"kind":"message","text":",prefix"}' | rustmaid --root ./instance replay -
```

迁移计划记录了原版对照、Python 保留范围和验收条件。混合插件用例记录了源文件指纹、输入以及预期的五次出站操作。[迁移计划](docs/rust-migration.md) · [运行验证](docs/rust-verification.md) · [三插件回放](docs/rust-compatibility.md) · [来源与许可证](NOTICE.md)
