# RustMaid

RustMaid 是用 Rust 编写的 Telegram 用户机器人，可以在自己的账号上运行 Wasm 插件。兼容版也支持 PagerMaid-Pyro 和 PagerMaid-Modify 插件。

## Docker 安装

在装有 Git 和 Docker Compose v2 的 Linux 终端中运行以下命令。

```sh
git clone --depth 1 https://github.com/zkysimon/RustMaid.git rustmaid && cd rustmaid && bash utils/docker.sh
```

选择 `1` 初始化，在 `instance/data/config.yml` 中填入 `api_id` 和 `api_hash`。再运行 `bash utils/docker.sh`，选择 `1` 并按提示登录 Telegram。

[Windows 和 Linux 安装包](https://github.com/zkysimon/RustMaid/releases) · [安装指南](INSTALL.md) · [Docker 镜像与旧插件](utils/docker.md)
