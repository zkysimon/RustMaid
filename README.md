# RustMaid

RustMaid 在一个 Telegram 账号上运行三类插件。主程序用 Rust 编写，管理连接、事件路由和实例数据。自家插件由 Wasmtime 执行。启用旧版 Python 插件时，主程序启动独立的兼容进程，Pyro 和 Modify 共用其中的 CPython 解释器，分别使用 Pyrogram 和 Telethon 的对象。

| 插件 | 放到实例中的文件 | 命令示例 |
| --- | --- | --- |
| RustMaid 原生插件 | `plugins/<id>/plugin.toml` 和 `plugin.wasm` | `,pm:ping` |
| PagerMaid-Pyro | `plugins/<name>.py` | `,pyro:get_status` |
| PagerMaid-Modify | `plugins/<name>.py` | `-modify:hl https://example.org` |

RustMaid 的源码和后续更新由本仓库发布。源码部署可以从 `main` 拉取更新后重新构建。[GitHub 仓库](https://github.com/zkysimon/RustMaid) · [升级已有实例](INSTALL.md#迁移更新与回退)

## 启动实例

基础程序可以独立于 Python 构建和运行。在源码根目录执行以下命令。Windows 使用 `target\release\rustmaid.exe`。

```sh
cargo build --locked --release -p rustmaid
target/release/rustmaid --root ./instance init
```

在 `instance/data/config.yml` 填写自己的 `api_id` 和 `api_hash`，或设置 `API_ID` 和 `API_HASH`。随后启动账号。

```sh
target/release/rustmaid --root ./instance run
```

同一实例目录只允许一个 Rust 主进程持有写锁。离线管理命令在实例停止时执行。运行中的实例通过已授权的 Telegram 命令或 Web 界面管理。下文的 `rustmaid` 指安装后的命令，从源码运行时可换成刚编译的可执行文件路径。升级旧实例前先停止旧进程并备份其数据。[安装与发行说明](INSTALL.md)

## 原生插件

示例 `ping` 收到命令后回复 `pong`。Rust SDK 使用 WIT v1 描述事件、命令、回复、存储和定时器。插件在清单中声明订阅和所需能力，编译后的同一组件可用于不同平台的 RustMaid。[示例源码](examples/ping/src/lib.rs) · [插件清单](examples/ping/plugin.toml) · [WIT 接口](crates/plugin-sdk/wit/plugin.wit)

在源码根目录执行以下三个命令即可构建示例组件。

```sh
rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown -p pagermaid-example-ping
cargo run --release -p pagermaid-plugin-sdk --features pack --bin pagermaid-plugin-pack -- target/wasm32-unknown-unknown/release/pagermaid_example_ping.wasm examples/ping/plugin.wasm
```

含有 `plugin.toml` 和 `plugin.wasm` 的目录就是可安装的插件包。

```sh
rustmaid --root ./instance plugin install ./examples/ping
rustmaid --root ./instance plugins
rustmaid --root ./instance plugin disable pm:ping
rustmaid --root ./instance plugin enable pm:ping
```

声明了 `settings` 能力的原生插件可以读取按插件 ID 保存的配置。例如，已安装的 `reminders` 插件可以通过 `rustmaid --root ./instance plugin setting reminders greeting "到时间了"` 设置 `greeting`。省略最后一个值可读取当前设置，追加 `--unset` 可清除它。

## 旧版插件

兼容发行包提供单独的 `pagermaid-legacy-host` 和 Python 依赖。本次 Windows x64 兼容包对应 CPython 3.13，Linux x86_64 兼容包对应 CPython 3.10。项目自有的 Python 运行时代码集中在 `compat/python/`，由可选宿主嵌入。主程序默认在自身可执行文件旁查找它，也可通过 `--legacy-host PATH` 或 `PAGERMAID_LEGACY_HOST` 指定。将插件需要的第三方依赖装进兼容宿主的 Python 环境。旧插件文件可以直接放进 `plugins/`。扩展名 `.py.disabled` 表示停用。需要手动选择方言时使用 `data/plugin_dialects.json`，例如 `{"my_command":"modify"}`。[兼容适配源码](compat/python/) · [最终兼容审计](docs/rust-compatibility.md#最终兼容审计)

启动时可用插件继续提供服务。损坏的组件或不可用的兼容宿主会出现在 `plugins` 清单的 `load_errors` 和健康状态中。热重载先验证新注册，再替换当前注册表。旧插件的被动回调、命令和事件循环心跳分别使用 `health.callback_timeout`、`health.command_timeout` 和 `health.watchdog_timeout`，默认值为 120、3600 和 60 秒。

三个系统共用前缀。默认前缀为 `-`、`,` 和 `，`。例如，账号本人可发送 `,prefix set .`，随后用 `.pm:ping`、`.pyro:命令`、`.modify:命令` 显式选择插件系统。普通事件监听可以同时观察一条更新。

## 离线验证

`replay` 将 JSON 行输入送入应用的插件路由，把产生的操作逐行写到标准输出。可用 `--responses` 指定预期调用和 Telegram 模拟返回值。输入、插件和数据目录均由调用方选择。

```sh
printf '%s\n' '{"id":1,"chat_id":101,"sender_id":101,"outgoing":true,"kind":"message","text":",prefix"}' | rustmaid --root ./instance replay -
```

迁移计划记录了原版对照、Python 保留范围和验收条件。混合插件用例记录了源文件指纹、输入以及预期的五次出站操作。[迁移计划](docs/rust-migration.md) · [运行验证](docs/rust-verification.md) · [三插件回放](docs/rust-compatibility.md) · [来源与许可证](NOTICE.md)
