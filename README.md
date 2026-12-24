# RustMaid

RustMaid 是用 Rust 编写的 Telegram 用户机器人，登录的是你自己的账号。Rust 核心负责连接、路由和内置命令；插件使用 PagerMaid-Pyro 或 PagerMaid-Modify 的 Python 接口，由独立工作进程运行。按名称安装插件即可，无需编译或指定类型。

每种 Linux 架构只有一个完整发行包和一种官方镜像，均含同一套 Pyro / Modify 兼容层。Docker 自带 CPython 和两个 SDK；裸机需要匹配的 CPython。个别插件仍可能需要额外依赖。[兼容说明](docs/rust-compatibility.md)

## 快速开始

推荐用 Docker Compose。以下命令在装有 Git 和 Docker Compose v2 的 Linux 终端运行。Windows 可以在 WSL 2 中用 Docker 的 Linux 容器。

```sh
git clone --depth 1 https://github.com/zkysimon/RustMaid.git rustmaid && cd rustmaid && bash utils/docker.sh
```

选择 `1` 初始化。在 `instance/data/config.yml` 中填入从 [Telegram](https://my.telegram.org/apps) 获取的 `api_id` 和 `api_hash`，再运行菜单、选择 `1` 并按提示登录。

**从旧 Core 或 Legacy 升级**：alpha.3 的更新器不识别新的单包格式。使用原 Compose 项目和实例挂载，先把固定标签改为新版本或 `latest`，再执行 `docker compose pull && docker compose up -d --no-build`。之后账号本人可用 `-update` 同时更新主程序和 Python worker。旧组件不再执行，磁盘文件和业务数据不会被转换成 Python 插件。[更新与回退](utils/docker.md#在容器内更新应用)

手动改了某个插件？在 Telegram 发送 `-reload 插件名` 重新加载它。只发 `-reload` 会重新加载全部插件。用 `-apt install`、`-apt update` 或 `-apt remove` 更改插件后会自动生效，不用再发一次 `-reload`。只有需要重启 RustMaid 主程序时，才用 `-restart`。这里的 `-` 可换成你配置的命令前缀。

[Linux x64 / ARM64 安装包](https://github.com/zkysimon/RustMaid/releases) · [二进制安装与源码编译](INSTALL.md) · [Docker 完整指南](utils/docker.md)
