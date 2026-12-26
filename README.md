# RustMaid

RustMaid 是用 Rust 编写的 Telegram 用户机器人，登录的是你自己的账号。Rust 核心负责连接、路由和内置命令；插件使用 PagerMaid-Pyro 或 PagerMaid-Modify 的 Python 接口，由独立工作进程运行。按名称安装插件即可，无需编译或指定类型。

每种 Linux 架构只有一个完整发行包和一种官方镜像，均含同一套 Pyro / Modify 兼容层。Docker 镜像自带 CPython 和两个 SDK，二进制安装脚本会自动准备匹配的 Python 环境。个别插件仍可能需要额外依赖。[兼容说明](docs/rust-compatibility.md)

## 一键安装

在 Linux 或 WSL 2 的交互式 Bash 终端中选择一种方式。两种方式都需要 `curl`，可以先[查看安装脚本](utils/quick-install.sh)。

### Docker 安装（推荐）

已有 Docker 可直接使用。缺少 Docker 时会自动运行 [Docker 官方安装脚本](https://get.docker.com)，在 systemd 主机上设置开机自启并启动服务。脚本也会补装缺少的 Compose 插件。安装和启动 Docker 可能需要 `sudo`。Telegram 授权后 RustMaid 自动在后台启动。[系统与权限说明](utils/docker.md#自动准备-docker)

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/zkysimon/RustMaid/main/utils/quick-install.sh) docker
```

### 二进制安装

适用于 Linux amd64 / arm64（glibc）。脚本优先使用兼容的 CPython 3.10。缺少解释器、共享库或 venv 时，会在安装目录内自动安装独立的 CPython 3.10.22，保留系统 Python。脚本校验下载并从发行包离线安装插件依赖，授权后在前台运行。

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/zkysimon/RustMaid/main/utils/quick-install.sh) binary
```

### 安装向导

先选择**安装父目录**，例如输入 `/opt` 会创建 `/opt/rustmaid`。父目录下不能已有名为 `rustmaid` 的目录、文件或符号链接。遇到同名路径会提示重新选择，不会覆盖。两种安装方式的实例数据都保存在安装目录的 `instance/` 中。

1. 选择简体中文、繁體中文、English 或日本語。回车默认简体中文。
2. 输入在 [Telegram](https://my.telegram.org/apps) 申请的 `api_id` 和 `api_hash`。如需网页面板，再设置至少 32 字节的访问密钥，直接回车则保持关闭。
3. 选择扫码或手机号码登录。扫码时在手机 Telegram 的「设置 → 设备 → 连接桌面设备」中扫描终端二维码。手机号码登录需输入国家或地区代码和验证码。已开启两步验证的账号按提示输入密码。

**已有 PagerMaid** 时选择迁移。向导只检测本机正在运行的 Docker 容器和 systemd 服务。找到一个就直接选用，多个时选择编号，找不到可用实例才询问目录。开始复制前会自动停止选中的旧实例。配置、数据和有效登录会话可复用，是否迁移受信任的插件会单独询问。请勿同时启动新旧实例。[迁移说明](INSTALL.md#从本机-pagermaid-迁移)

请妥善保管实例目录中的密钥和会话。启用面板后可在宿主机打开 [RustMaid 控制台](http://127.0.0.1:3333/admin)。以 `/opt/rustmaid` 为例，Docker 管理菜单为 `bash /opt/rustmaid/utils/docker.sh`，二进制版再次启动使用 `/opt/rustmaid/start.sh`。

面板默认跟随实例语言，右上角的语言菜单只改变当前浏览器的显示。账号本人可以在 Telegram 中发送 `-lang` 查看可选语言，发送 `-lang ja` 等命令切换内置模块的语言。设置了 `PGM_LANGUAGE` 时运行环境优先。

**从旧 Core 或 Legacy 升级**：alpha.3 的更新器不识别新的单包格式。使用原 Compose 项目和实例挂载，先把固定标签改为新版本或 `latest`，再执行 `docker compose pull && docker compose up -d --no-build`。之后账号本人可用 `-update` 同时更新主程序和 Python worker。旧组件不再执行，磁盘文件和业务数据不会被转换成 Python 插件。[更新与回退](utils/docker.md#在容器内更新应用)

在 Telegram 发送 `-reload`，RustMaid 会先清理旧监听器、定时任务和后台协程，再在原 Python 进程中加载全部已启用插件。单个插件导入失败时，其余插件仍会加载。旧写法 `-reload 插件名` 也会重载全部插件，忽略名字。

`-apt install 插件甲 插件乙` 支持批量安装。某个插件加载失败时，只撤销该插件的安装或恢复其旧版本，回执会分别列出成功和失败的插件。安装、更新和移除后自动重载。需要重启主程序时用 `-restart`。

用 `-apt source list` 查看插件源。`-apt source prefer 3` 优先使用当前列表中的第 3 个源，`-apt source prefer default` 恢复默认顺序。已安装插件保持原更新来源。[同名插件的选择规则](INSTALL.md#设置首选插件源)

回复可信的 `.py` 附件发送 `-apt install` 可直接安装，插件将以 RustMaid 进程的权限运行。升级前请核对 `log_chatid`，启用日志后 `-log` 和 `-uslog` 会向该目标发送消息。[配置、日志和聊天备份](INSTALL.md#配置与日志)

### 在收藏夹执行命令

只接受当前账号本人直接发送的新消息。`-` 可换成你配置的命令前缀。

- `-sh ls -la | head` 在实例目录执行系统 Shell 命令，返回标准输出和错误输出。没有输出时显示退出状态。长输出作为 `output.log` 发送，最多保留 16 MiB。Docker 部署时命令在容器内运行。
- `-eval sum(range(10))` 返回 `45`。也支持多行 Python、`import`、`await` 和 `print`，例如 `-eval print(message.id, chat.id)`。`client` 和 `bot` 指向当前账号的 Pyrogram 客户端。

这两条命令拥有 RustMaid 进程的权限。只执行你理解的代码，输出会发到 Telegram 收藏夹。

[Linux x64 / ARM64 安装包](https://github.com/zkysimon/RustMaid/releases) · [二进制安装与源码编译](INSTALL.md) · [Docker 完整指南](utils/docker.md)
