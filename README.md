# RustMaid

RustMaid 是用 Rust 编写的 Telegram 用户机器人。它登录的是你自己的 Telegram 账号，不是 BotFather 创建的机器人账号。你可以在聊天里用内置命令管理插件、查看运行状态，也可以安装 Wasm 插件来扩展功能。已有 PagerMaid 插件的用户可以用兼容版逐步迁移，不必先重写插件。

主分支的预发行使用递增版本标签，例如 `v2.0.0-alpha.3`、`v2.0.0-alpha.4`。执行 `rustmaid --version` 可与发布页上的版本核对。[GitHub Releases](https://github.com/zkysimon/RustMaid/releases)

## 选哪个版本？

| | Core 原生版 | Legacy 兼容版 |
| --- | --- | --- |
| 内置命令、Wasm 插件 | 支持 | 支持，同一套 Rust 核心 |
| PagerMaid 的 Python 插件 | 不支持 | 通过独立的 Python 兼容进程运行 Pyro / Modify 插件 |
| Python 环境 | 不需要 | Docker 镜像自带；手动安装需准备匹配的 CPython |
| Docker 标签 | `ghcr.io/zkysimon/rustmaid:latest` | `ghcr.io/zkysimon/rustmaid:legacy` |
| Linux 下载包 | 下载 `rustmaid-core-…` | 先装 Core，再把同版本、同架构的 `rustmaid-legacy-…` 解压到同一安装目录 |

**新安装、没有旧 Python 插件：选 Core。** 还在用 PagerMaid-Pyro 或 PagerMaid-Modify 的插件，就选 Legacy。兼容版不等于所有旧插件都能直接运行；第三方插件可能还需要自己的依赖，或用到了尚未适配的接口。[旧插件兼容说明](docs/rust-compatibility.md)

## 快速开始

推荐用 Docker Compose。以下命令在装有 Git 和 Docker Compose v2 的 Linux 终端运行。Windows 可以在 WSL 2 中用 Docker 的 Linux 容器。

```sh
git clone --depth 1 https://github.com/zkysimon/RustMaid.git rustmaid && cd rustmaid && bash utils/docker.sh
```

选择 `1` 初始化。在 `instance/data/config.yml` 中填入从 [Telegram](https://my.telegram.org/apps) 获取的 `api_id` 和 `api_hash`，再运行菜单、选择 `1` 并按提示登录。需要 Legacy 时，按 [Docker 指南](utils/docker.md#切换兼容版与回退) 将项目 `.env` 的 `RUSTMAID_IMAGE_TAG` 设为 `legacy`。

官方镜像首次换到支持容器内更新的版本后，账号本人发送 `-update` 即可从 GitHub Releases 更新应用。Core 仍是 Core，Legacy 会同时更新对应的 Python 工作进程；不会重新拉镜像或覆盖插件和会话。[更新与回退](utils/docker.md#在容器内更新应用)

手动改了某个插件？在 Telegram 发送 `-reload 插件名` 重新加载它。只发 `-reload` 会重新加载全部插件。用 `-apt install`、`-apt update` 或 `-apt remove` 更改插件后会自动生效，不用再发一次 `-reload`。只有需要重启 RustMaid 主程序时，才用 `-restart`。这里的 `-` 可换成你配置的命令前缀。

[Linux x64 / ARM64 安装包](https://github.com/zkysimon/RustMaid/releases) · [二进制安装与源码编译](INSTALL.md) · [Docker 完整指南](utils/docker.md) · [Wasm 插件示例](examples/ping/)
