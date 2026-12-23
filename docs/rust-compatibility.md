# RustMaid 离线兼容验收

用同一个 Rust 实例加载 Pyro 的 `get_status.py`、Modify 的 `hyperlink.py` 和原生 Wasm `ping` 组件。四条合成更新应产生五次有序的出站操作。所有 Telegram 响应都来自本地文件，所有 ID、访问哈希和消息都是测试数据。完整输入和响应脚本可以独立于旧 PagerMaid 发行包使用。[输入](../rust-tests/fixtures/events.ndjson) · [预期请求及模拟响应](../rust-tests/fixtures/responses.ndjson) · [预期输出](../rust-tests/fixtures/expected.ndjson)

## 最终兼容审计

### 当前插件行为

- 使用普通命令名，如 `,ping`。聊天、终端和控制台按同一插件名选取安装源、启停和更新，已启用的原生插件在命令重名时优先。整套应用使用 `-update`，插件使用 `-apt update`。[使用说明](../README.md)
- 在收藏夹，直接发送 `,help id` 会编辑这条命令，显示用法和权限。Telegram 有时把收藏夹内本人发出的消息标为入站，RustMaid 会用当前登录账号、原始发送者和收藏来源核对。转发到收藏夹的命令文本不会触发这项补正。[收藏夹消息判断](../crates/model/src/saved_message.rs)
- 帮助、状态和插件列表会保留粗体、行内代码及适用的链接。当前登录的 Telegram 账号有 Premium 时，可表示为富文本的正文使用 Telegram 的富消息布局。普通账号收到带格式实体的常规消息。帮助中的插件说明和别名按原文显示，`,apt export` 输出可直接复制的安装命令。`,log` 和 `,uslog` 将文字笔记存入本人的收藏夹，并保留 Telegram 格式实体或解析笔记中的 Markdown。[消息格式](../crates/model/src/formatted.rs) · [Telegram 发送实现](../crates/telegram/src/actions/text.rs)
- 套接字和账号会话由主进程持有。受管插件可在已获授权的账号上下文中调用旧 Web 启停、二维码登录和管理接口。兼容函数 `login(user)` 保留单参数形式，HTTP 请求和凭据从当前请求上下文取得。真实部署域名、浏览器和 Telegram 的端到端互通仍需对应的在线账号验证。
- 老插件的 `sh`、`eval` 相关接口提供只读版本查询、简单文本和有界算术。聊天回显限定在本人收藏夹。任意进程启动、Python 脚本执行和远程 shell 均未开放。[诊断实现](../crates/services/src/diagnostics.rs)
- `attach_report()` 已从两个旧插件环境移除。旧日志函数只做本地记录，Sentry 和 Mixpanel 不再收集或发送事件。本人在收藏夹中可手动使用 `,send_log` 取回筛选过的运行记录。[日志回归](../crates/legacy-facade/tests/log_privacy.rs)

### 当前版本实测

`pagermaid.enums.command.CommandHandlerFunc` 和 `CommandHandlerDecorator` 在 Pyro、Modify 中都接受一个位置参数 `(x, /)`，返回传入的对象。插件应调用 `CommandHandlerFunc(callback)`。在 CPython 3.10 上，先前可用的 `CommandHandlerFunc(x=callback)` 现在会抛出 `TypeError`。这个约定只作用于这两个别名。

当前的两个 Linux 发行目标都运行参数绑定回归，并用打包后的 worker 对照冻结签名。每个目标要求 Pyro 严格匹配 524/525 项声明、Modify 匹配 426/427 项，两个方言各保留主动移除的 `attach_report()` 一项缺失。[参数调用回归](../crates/legacy-services/tests/reference_types.rs) · [发行验收](https://github.com/zkysimon/RustMaid/actions/workflows/build.yml)

提交 `e6e3f10` 的打包验收已在 Linux 和 Windows 的 x64、ARM64 四端确认上述 950 项全部严格匹配，调用形态差异为零。该次 Windows ARM64 任务随后在以普通账号启动独立的升级测试程序时被系统拒绝，整轮发行未发布。[四平台验收步骤](https://github.com/zkysimon/RustMaid/actions/runs/51059816905)

#### 提交 `63b48f3` 的本地审计

每个平台逐行比较了 3,018 项。相对改名前的冻结构建，唯一失去匹配的是主动移除的 `attach_report()`，在 Pyro 和 Modify 中各计一项。两端均已解析 950/952 项历史声明，查找和检查错误均为零。[逐平台统计与二进制指纹](../rust-tests/observed/unified-apt.json)

| 平台 | 全表严格匹配 | 上轮匹配、本轮失配 | 历史声明严格匹配 | 已解析但调用形态不同 | 未解析声明 | 四份归档绑定 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Windows x64 | 3,012/3,018 | 2 | 950 | 0 | 2 | 521/521 |
| Linux x86_64 | 2,998/3,018 | 2 | 946 | 4 | 2 | 521/521 |

该提交在 Linux 上的四条调用形态差异来自两个方言各自导出的 `CommandHandlerFunc` 和 `CommandHandlerDecorator`。同版本历史 CPython 上的 `typing.NewType` 接受相同的参数。严格接口审计保留了这些差异、托管 SDK 子类的类型名以及移除的上报入口，退出码为 1。[Windows 接口表](../rust-tests/observed/unified-apt-windows-surface.json.gz) · [Linux 接口表](../rust-tests/observed/unified-apt-linux-surface.json.gz)

四份原始插件归档中的 Pyro 186 项和 Modify 335 项均按原调用方式绑定，退出码为 0。两端的混合回放均匹配全部五个有序动作。安装示例插件后，普通命令 `,ping` 返回 `pong`，停用示例后由内置命令响应。[Windows 归档绑定](../rust-tests/observed/unified-apt-windows-declarations.json.gz) · [Linux 归档绑定](../rust-tests/observed/unified-apt-linux-declarations.json.gz)

### 改名前的冻结构建

Windows x64（CPython 3.13.15）和 Linux x86_64（CPython 3.10.22）分别核对了改名前保存的主程序、兼容工作进程和审计工具的 SHA-256，再用对应平台的审计工具启动工作进程。对应的源码指纹为 `d2748fd9e9015fec870d30f86fa0b06312156357b20f971d5297e35aced81702`，覆盖 351 个冻结输入，另有 7 个测试输入。全表按方言、分组和路径与上一轮逐行对比，同一路径在两个方言中各计一项。[本轮报告](../rust-tests/observed/call-shapes.json) · [上一轮基线](../rust-tests/observed/reacted-filter.json)

| 平台 | 全表严格匹配 / 3,018 | 上轮匹配、本轮失配 | 历史声明严格匹配 / 952 | 已解析但调用形态不同 | 未解析声明 | 四份归档的绑定 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Windows | 2,966 | 0 | 920 | 2 | 30 | 521/521 |
| Linux | 2,952 | 0 | 916 | 6 | 30 | 521/521 |

上轮全表中，Windows 匹配的 2,676 行和 Linux 匹配的 2,677 行全部保留，本轮分别新增 290 和 275 行严格匹配。两端均在 952 项历史声明中解析了 922 项。Pyro 为 510/525，Modify 为 412/427。每端各恢复 214 项，上轮的 244 项未解析降至 30 项。两个方言的 `pagermaid.web.api.login:login` 都新增可选的仅关键字参数 `request=None`。Linux 另外四行来自两种方言各自导出的 `CommandHandlerFunc` 和 `CommandHandlerDecorator`。历史 CPython 3.10.22 上的 `typing.NewType` 同样接受关键字 `x`，冻结的 Windows 参考签名将 `x` 记作仅限位置参数。四行均计入严格差异。

两端的严格审计均返回 1，工作进程均正常退出，查找和检查错误均为 0。单独的归档审计均返回 0，Pyro 的 186 处和 Modify 的 335 处声明全部按原调用方式绑定。关联测试在 Linux 全工作区通过 300 项，在 Windows 通过 7 项指定回归。两端各通过 11 组会话检查（含直接 `await` 和 `async with`）、Pyro 和 Modify 各 60 项命令行为对照，并在混合回放中匹配了全部 5 个有序动作。产品运行时 Python 共 300 行，预算为 300 行。

[Windows 接口表](../rust-tests/observed/call-shapes-windows-surface.json.gz) · [Windows 归档绑定](../rust-tests/observed/call-shapes-windows-declarations.json.gz) · [Linux 接口表](../rust-tests/observed/call-shapes-linux-surface.json.gz) · [Linux 归档绑定](../rust-tests/observed/call-shapes-linux-declarations.json.gz)

### RustMaid 改名后的验证

项目显示名为 **RustMaid**，Cargo 主包和可执行命令为 `rustmaid`，可选工作进程仍使用 `pagermaid-legacy-host`。在两个平台用旧程序创建的临时实例做升级检查时，旧程序运行期间新程序均被同一实例锁拦住。旧程序退出后，`rustmaid` 通过原有的 `PAGERMAID_ROOT` 打开实例，保留配置文件的原始字节，并识别已安装的 Wasm 插件。

改名源码（`a178a6e9ea5a3950`）的 Windows 和 Linux 调试构建均复现冻结审计的全部 3,018 行观测和 521 项绑定，混合回放均匹配 5 个有序动作。Linux 全工作区 300 项通过，0 失败、0 跳过。Windows 的 4 项 CLI 入口测试及旧重启回执恢复测试通过。Windows 首次混合回放在工作进程启动阶段超时，按相同的 30 秒启动时限复测通过。[改名后验证记录](../rust-tests/observed/rustmaid-rename.json)

现有 `pagermaid-*` 的 `2.0.0-alpha.1` 安装包来自更早的候选版。本轮冻结审计和改名后的源码验证有各自的二进制指纹。[安装与升级](../INSTALL.md)

### 该冻结构建的部署与线上验证边界

- 应用升级由部署端切换发行包。旧 `,update` 在线自更新尚未恢复，原生 `POST /pagermaid/api/bot_update` 返回 HTTP 501。`apt update` 可更新已安装的插件包。
- Rust 主进程持有 Web 监听器。开启 `WEB_ENABLE` 时，兼容层的 `Web.start()` 和 `Web.stop()` 均抛出 `NotImplementedError`。旧版远程 shell、eval、安装、更新和重启入口未挂载到兼容 ASGI 路由。
- QR SDK 已恢复非交互入口 `sign_in_qrcode` 和 `authorize_by_qrcode_web`。旧版交互式终端登录和直接切换数据中心仍有限制。Web 二维码、passkey 和两步验证已完成离线串接，真实浏览器、部署域名和 Telegram 的线上互通尚未验证。

## 运行回放

当前示例组件在话题中响应普通命令 `,ping`。上方的冻结报告使用改动前的回放输入，复核历史二进制时应配套使用当时的事件和组件。[冻结时的回放输入](https://github.com/zkysimon/RustMaid/blob/f8170be29f6d8097ddd4b42f42ed9d3c107ecc83/rust-tests/fixtures/events.ndjson)

测试使用 Rust 主程序和包含 `plugin.toml`、`plugin.wasm` 的打包示例。也可以直接指定编译得到的组件文件，此时使用仓库示例清单。Windows 验收使用 PowerShell 7.4 或以上版本，Linux 可直接使用 Bash。混合模式还需要与主程序配套的旧插件宿主、它使用的 CPython 及两个固定的 SDK。若依赖装在虚拟环境中，将 `VIRTUAL_ENV` 指向该环境。下面的 `snapshots` 是保存 Pyro ZIP 的本地目录。[构建示例组件](../examples/ping/README.md) · [旧宿主](../crates/legacy-host/README.md)

```powershell
$ext = if ($IsWindows) { '.exe' } else { '' }
$app = "./target/debug/rustmaid$ext"
$hostExe = "./target/debug/pagermaid-legacy-host$ext"
$ping = './crates/wasm/tests/fixtures/ping.wasm'

./rust-tests/check-replay.ps1 -Application $app -PingPackage $ping -ArchiveDirectory ./snapshots -LegacyHost $hostExe
./rust-tests/check-replay.ps1 -Application $app -PingPackage $ping -NativeOnly
```

验收脚本把两个经校验的源码和组件装入新建的临时实例，运行以下入口。它保留子进程的标准错误，单独解析标准输出，逐行检查 `{"type":"action","action":{...}}`。退出失败、缺少请求、请求顺序或字段不符、多余输出都会使验收失败。`-NativeOnly` 对相同的四条更新只装入原生组件，期望唯一的 `pong` 回复，可以在没有旧插件归档及 Python 的环境中验证。[验收脚本](../rust-tests/check-replay.ps1)

```text
rustmaid --root ROOT --legacy-host WORKER replay events.ndjson --responses responses.ndjson
```

在 Linux 上从仓库根目录运行 Bash 验收。脚本使用系统的 `unzip`、GNU coreutils、Perl 及其标准库 `JSON::PP`，沿用同一份来源清单和 SHA-256。它对标准输出独立解析 JSON，对混合模式要求恰好五条、原生模式恰好一条，并检查每条操作的字段和顺序。将 `bin` 指向实际构建目录。本次 Linux 验证使用工具链的 `main-verified-target/debug`。

```bash
bin="${PAGERMAID_TEST_BIN:-${CARGO_TARGET_DIR:-target}/debug}"
archives="${PAGERMAID_TEST_CATALOG_DIR:-./snapshots}"
bash rust-tests/check-replay.sh "$bin/rustmaid" crates/wasm/tests/fixtures/ping.wasm "$archives" "$bin/pagermaid-legacy-host"
bash rust-tests/check-replay.sh "$bin/rustmaid" crates/wasm/tests/fixtures/ping.wasm --native-only
```

Linux 和 Windows 的检查都创建独立的实例目录，只复制指定的清单和组件，运行后清理。子进程只继承必要的操作系统及 SDK 运行路径。Linux 脚本支持 `VIRTUAL_ENV`，也可从指向虚拟环境解释器的 `PYO3_PYTHON` 定位已安装的 SDK。[Linux 验收脚本](../rust-tests/check-replay.sh)

### 预期和实际观测到的出站请求

事件含 `id`、`chat_id`、`sender_id`、`text`、`outgoing`、`kind`、`topic_id` 和 `raw`。前三条的 `raw.tl` 为一个装箱的 layer 233 更新，`raw.users` 和 `raw.chats` 是独立装箱的实体，均使用标准 Base64。测试账号为 101。三个编辑请求的目标都是 `inputPeerUser(user_id=202, access_hash=202)`。第四条直接使用归一化事件字段。`responses.ndjson` 每行的 `expect` 匹配一个操作，`value` 是返回给调用方的本地结果。`expected.ndjson` 保存独立的完整标准输出，验收会检查每个 JSON 对象的所有字段。

| 更新 | 按顺序观察的请求 |
| --- | --- |
| 1，自己发出的 `,get_status` | ① `users.getUsers([inputUserSelf])`，返回含有高级用户和限时表情状态的向量。② `messages.editMessage` 编辑对话 202 的消息 1，正文为「你的自定义 emoji 状态是 🔥 （有效期至：2024-01-01 08:00:00）」。`MessageEntityCustomEmoji` 的文档 ID 为 17，UTF-16 的 offset 为 16、length 为 2。 |
| 2，自己发出的 `-hl https://example.invalid/catalog` | ③ 编辑对话 202 的消息 2 为「正在生成 . . .」，无实体并设置 `no_webpage`。④ 再次编辑同一条消息，正文为七个 U+3164，带有 offset 0、length 7 的 `MessageEntityTextUrl`，URL 与输入相同并设置 `no_webpage`。 |
| 3，对方发出的 `-hl https://example.invalid/denied` | 零次请求。此监听器声明了 `outgoing=True`。 |
| 4，自己在话题 17 发出的 `,ping` | ⑤ `reply`，正文 `pong`，`chat_id=-1000000000901`、`message_id=4`、`extra.topic_id=17`。 |

前四个请求的 `expect.extra.tl` 取自旧版单一客户端 RPC 边界的**实际序列化请求**，覆盖方法、标志位、目标、文本、实体及顺序。模拟的编辑响应由相同的离线用户、消息和时间生成。已用固定的 Pyrogram 与 Telethon 解码器逐个读至数据末尾。还在隔离的旧版测试副本内重放了前三条输入，通过两个原样回调核对了四个请求的每个字节及第三条输入的静默行为。原生回复由示例组件的契约给出。[旧版回调断言](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/tests/unified/catalog/callbacks.py) · [旧版离线消息工厂](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/tests/unified/offline.py) · [原生 ping 源码](../examples/ping/src/lib.rs)

## 已发布插件来源

| 本地测试名 | 上游仓库及修订 | 归档内路径 | 源码 SHA-256 |
| --- | --- | --- | --- |
| `get_status.py` | TeamPGM/PagerMaid_Plugins_Pyro · `cc82a684c63381abfa87738621e9515865f3c64a` | `get_status/main.py` | `2d9ce5a786e92c43e8ff2d1db664751297fb4291d23224b808aaab817f721c46` |
| `hyperlink.py` | TeamPGM/PagerMaid_Plugins · `75d9a59ef24e2b51baf121bcc8211e62ae567cd2` | `old_plugins/hyperlink.py` | `3af8ded48ab34701ffd050e23564ddd8fbfa9c78d21731a7244848400967160d` |

Modify 归档的 MIT 许可证允许再分发。仓库保留了含作者署名的 594 字节源码和原始许可声明。Pyro 固定归档中未找到该插件的再分发许可，脚本从本地 ZIP 仅读取指定的 2,309 字节成员。它对源码与许可证校验 SHA-256，保留字节和换行，对目标目录中已有的同名文件也执行校验。清单另附当时两个完整 ZIP 的指纹，校验源码采用成员指纹，以允许上游重新压缩相同内容。[来源清单](../rust-tests/fixtures/sources.json) · [MIT 声明](../rust-tests/fixtures/LICENSE-hyperlink.txt) · [旧版固定归档及索引](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/tests/legacy_plugins/README.md)

已有归档时可以单独提取样本。此命令只读取归档、校验并写文件。

```powershell
$reviewed = Join-Path ([IO.Path]::GetTempPath()) 'pagermaid-reviewed-callbacks'
./rust-tests/prepare-samples.ps1 -ArchiveDirectory ./snapshots -Destination $reviewed
```

首次取得归档时，在 `snapshots` 下保存为 `pyro-cc82a684c63381abfa87738621e9515865f3c64a.zip`。回放阶段只读取本地文件。[固定 Pyro ZIP（GitHub 反代）](https://git.llc/codeload/TeamPGM/PagerMaid_Plugins_Pyro/zip/cc82a684c63381abfa87738621e9515865f3c64a)

## 新版 Rust 验证

2026-12-21 在 Ubuntu 24.04 WSL2 x86_64 上实际运行了 `pagermaid` 与 `pagermaid-legacy-host` 2.0.0-alpha.1（Rust 1.100.1 release）、CPython 3.10.22 和两份固定的 layer 233 SDK。使用 `build/PagerMaid-Rust/examples/ping` 内原样配套的清单与 23,269 字节 Wasm 组件（Rust 1.100.1，SHA-256 `47932ac86e0ea650e3c254f73f16ab78908e5e91f9456b7e20955ec653544e78`）。两个原样旧插件和原生组件在同一临时实例中执行。

| 入口 | 实际输出 | 退出码 |
| --- | --- | --- |
| 主程序混合回放 | 上表的五条有序记录，共 876 字节。完整 stdout 与预期文件逐字节相同，SHA-256 `139e7d0ba09b5382ec22b0bda45b9e034d3414c2f9dc978fab9cd2a0e2a7f850`。四个原始 RPC 均使用主 DC，入站 `-hl` 没有产生第六条请求。 | 0 |
| 主程序原生回放 | 相同四条输入，只产生最后一条话题回复，120 字节，SHA-256 `d9056f18e341d2c63430664f26e58584d142caf557607f85ed5ca74aaeb30616`。 | 0 |

直接启动指定二进制后，又用同批、逐字节核对的可执行文件副本捕获 stdout 复测，以免并行构建替换文件影响指纹。独立旧宿主也实际注册了 Pyro `get_status`、Modify `hl` 的消息及编辑监听。通过其标准管道送入前两条更新，四个 RPC 均与预期 TL 字节相符。[Linux 运行记录与二进制指纹](../rust-tests/observed/linux.json) · [完整混合回放 stdout](../rust-tests/fixtures/expected.ndjson)

### 迁移时需核对的接口

账号适配器可接续标准生产环境的 Pyrogram、Telethon SQLite 会话和受支持的会话字符串。当前网络配置支持 SOCKS5。测试数据中心、未知的 Telethon 端点和需要独立 CDN 会话的媒体重定向仍有限制。Web 端的 Telegram passkey 登录已接入父进程账号状态机，离线覆盖和部署限制见下文「Web 控制台与账号登录」。已有普通媒体请求和指定 DC 的 RPC 仍通过单一托管账号发送。[旧宿主协议](../crates/legacy-host/README.md) · [账号适配器](../crates/app/src/account.rs)

当时的候选版由部署端切换发行包升级。该版原生控制台对应用自更新请求 `POST /pagermaid/api/bot_update` 返回 HTTP 501。`apt update` 用于更新已安装的目录插件。旧版依赖 Git 修改部署目录的更新命令不计入本轮功能恢复。实例级备份和恢复可通过本人命令或离线 CLI 执行。[升级与回退](../INSTALL.md#迁移更新与回退) · [备份与恢复](../crates/services/README.md#backup-and-restore)

### 固定候选版的旧插件 API 对照

同一份干净源码以 Rust 1.100.1 构建主程序、兼容宿主和审计工具，产品源码指纹为 `cb1a3cb85675956643728f516e34061303346348d1e7a13b691047aedc72541b`。测试使用从兼容包离线安装的 Linux CPython 3.10 环境。严格审计完成并返回 **1**，所有差异均保留。下表每格依次为**已解析 / 严格匹配 / 参考项**。

| 检查组 | Pyro | Modify |
| --- | --- | --- |
| 固定目录导入 | 156 / 145 / 156 | 155 / 153 / 155 |
| 历史声明模块 | 64 / 64 / 88 | 60 / 60 / 83 |
| 历史声明符号 | 365 / 342 / 525 | 291 / 278 / 427 |
| SDK 模块 | 3 / 3 / 3 | 4 / 4 / 4 |
| SDK 符号 | 1,110 / 1,101 / 1,110 | 232 / 227 / 232 |
| 旧装饰器签名 | 3 / 3 / 3 | 2 / 2 / 2 |
| 直接 SDK 对象身份 | 105 / 105 / 105 | 103 / 103 / 103 |
| 服务、权限和注册角色检查 | 11 / 11 / 11 | 11 / 11 / 11 |

311 个目录导入全部解析，298 个记录形态完全相同。剩下的 13 项涉及 CPython 上的枚举签名和元类、托管客户端的类名和 `pyromod.listen.Client` 的元数据。1,342 项 SDK 符号全部可查。对四份原始 ZIP 的独立验收返回 **0**，186 个 Pyro 声明和 335 个 Modify 声明全部绑定成功。[完整形态审计](../rust-tests/observed/linux-worker-audit.json.gz) · [逐项声明绑定](../rust-tests/observed/linux-declaration-bindings.json.gz)

更广的 v1.5.14 框架声明清单中，952 项有 656 项可查，其中 620 项严格匹配、36 项形态有变，另外 296 项未按原路径或类级描述符解析。在这次 `cb1a3cb8` 候选构建中，`pagermaid.utils.SessionConvert`、`pagermaid.web.api.web_login.WebLogin` 和 `pagermaid.modules.mixpanel.Mixpanel` 均在缺失清单内。已执行的两个原样插件、静态绑定清单和完整框架审计各自有独立的证据。[运行指纹与统计](../rust-tests/observed/linux.json) · [复测命令](../crates/compat-audit/README.md)

### Windows MSVC 候选版

同一 `cb1a3cb8` 产品源码在 Windows x64、CPython 3.13.15 下解析了 311/311 个目录导入，其中 305 项形态完全匹配。521/521 个归档声明成功绑定。完整框架清单有 612/952 项严格匹配，44 项形态有变，296 项未按原路径或类级描述符解析。1,342 个 SDK 符号均可查，其中 1,328 项严格匹配。原始记录保留同一项在两个平台上的不同结果。[Windows 审计汇总](../rust-tests/observed/windows-rc-cb1a3cb8-summary.json) · [严格 API 明细](../rust-tests/observed/windows-rc-cb1a3cb8-worker-audit.json.gz) · [逐项声明绑定](../rust-tests/observed/windows-rc-cb1a3cb8-declaration-bindings.json.gz)

## `load_all()` 热重载回归

Pyro 和 Modify 插件都可以沿用旧导入和调用方式。

```python
from pagermaid.common.reload import load_all

async def initialize_plugins():
    await load_all()
```

`load_all()` 保留已加载模块和回调对象，处理本次清单里新列入的插件，刷新本地插件元数据，然后依次等待 `load_success` 与 `startup`。真正的热重载由 `await reload_all()` 触发。旧插件的 `reload_pre` 在替换模块导入前执行，新插件运行 `load_success`。两个库函数都返回 `None`。

回归通过真实 CLI、兼容子进程和两个 SDK，在临时实例中替换磁盘上的插件源码。对两个 SDK 分别核对，消息 1、4 进入旧处理器，6、8 进入新处理器，每条执行一次，总共得到 8 个 `updates.getState` 请求。独立用例将一个 Modify 插件加入现有清单，两次并发加载保留同一回调对象，两个后续探针合计产生两个请求。[用例源码](../crates/app/tests/legacy_load_all.rs)

两项真实 SDK 回归在 Linux 和 Windows MSVC 均通过。Linux 全工作区另外核验了包含这两项在内的 211 项测试，0 项失败或跳过。严格审计确认 Pyro 和 Modify 各恢复 1 项，均为无参数异步函数 `pagermaid.common.reload:load_all`。952 项声明中，Linux 的严格匹配数从 620 升至 622，Windows 从 612 升至 614。该次审计在两个平台均有 294 项未按原路径或描述符解析，退出码为 1。四份插件归档的 521 项声明在两个平台均成功绑定。当前运行时 Python 共 3 个文件、298 行有效代码，本次增加的 17 行用于等待钩子、串行化加载并处理嵌套调用。[增量验收收据](../rust-tests/observed/load-all.json)

在已安装固定 SDK 的环境中运行如下命令。形态审计使用与上节相同的 v1.5.14 基线。

```sh
cargo build --locked -p rustmaid -p pagermaid-legacy-host -p pagermaid-compat-audit
cargo test --locked -p rustmaid --test legacy_load_all -- --ignored --nocapture
cargo run --locked -p pagermaid-compat-audit -- --legacy-host target/debug/pagermaid-legacy-host --report load-all-surface.json
```

## 旧插件的 `SessionConvert` 会话转换

Pyro 和 Modify 插件可以从 `pagermaid.utils` 或 `pagermaid.utils._session_manager` 导入同一个类。构造函数、两个格式检测方法、两个读取方法和两个导出方法都是同步调用，可以在 SDK 的异步回调里直接使用。

```python
from pagermaid.utils import SessionConvert

def export_pyrogram(source, destination, api_id):
    converter = SessionConvert.from_telethon_file(file=source)
    return converter.pyrogram_file(file=destination, api_id=api_id)
```

类常量 `PYROGRAM_VERSION` 和 `TELETHON_VERSION` 保留旧值 `3` 和 `7`。`pyrogram_file` 使用固定版 Pyrogram 的 v7 数据库结构新建文件，并返回 `True`。从 Telethon 导出时可以单独覆盖 `api_id`、`user_id` 和 `is_bot`，包括显式传入 `None` 或 `False`。源文件缺少账号身份时会保留空值。显式传入 `api_id=None` 会在 SQLite 中保存 `NULL`，旧接口再次读取这个字段时返回 `0`。

转换器在同一个 SQLite 读事务中核对源会话，再迁移缓存的用户、群组和频道，以及全局和频道更新进度。SQLite 打开使用预写日志的源文件时可能创建 `-wal` 和 `-shm` 辅助文件。反向调用 `from_pyrogram_file` 和 `telethon_file` 会写出 Telethon v7 文件，并返回传入的目标路径对象。固定版 Telethon 首次打开时会将其升级到 v8。

Windows 在写入新的会话文件前会校验临时目录和文件的访问控制，仅授予所有者、SYSTEM 和管理员访问权限。目标文件系统无法应用这些权限时，导出会在写入会话前返回错误。显式导出到已有的 Telethon 目标数据库时，保留其现有 Windows 访问控制。

以下测试通过 Rust 的 `replay` 命令加载两类旧插件，传入临时生成的 SQLite 文件，使用 Pyrogram 与 Telethon 自己的存储类重新读取输出，同时检查源文件和两套 SDK 的出站操作。[端到端用例](../crates/app/tests/legacy_session_convert.rs)

```sh
cargo build --locked -p rustmaid -p pagermaid-legacy-host -p pagermaid-compat-audit
cargo test --locked -p rustmaid --test legacy_session_convert -- --ignored --nocapture
cargo test --locked -p pagermaid-legacy-services session_files::convert
cargo run --locked -p pagermaid-compat-audit -- --report session-convert-surface.json
cargo run --locked -p pagermaid-compat-audit -- --archives ./snapshots --report session-convert-declarations.json
```

本次验证使用 Windows x64 的 CPython 3.13.15、Linux x86_64 的 CPython 3.10.22，以及固定版 Pyrogram 2.0.155.dev10 和 Telethon 1.45.0。两个平台都恢复了 32 个精确匹配项，分别来自两个插件方言、两个导入路径，以及每条路径下的类和七个成员。上一轮的 `load_all()` 继续精确匹配。[逐平台验证结果](../rust-tests/observed/session-convert.json)

| 观测 | Linux | Windows |
| --- | ---: | ---: |
| 严格匹配的旧框架声明 | 622 → 654 / 952 | 614 → 646 / 952 |
| 未解析的旧框架声明 | 294 → 262 | 294 → 262 |
| 四份归档中成功绑定的插件声明 | 521 / 521 | 521 / 521 |

完整接口审计仍返回 `1`，归档声明审计返回 `0`。Linux 全工作区通过 223 项测试，没有失败或跳过。两个平台还分别用两套旧版写入器生成 Pyrogram v3 和 Telethon v7 文件。每个平台完成四条转换路径，输出均由相应 SDK 重新打开，出站操作数为 0。

## 旧插件的 `WebLogin` 登录初始化

合并版将 Modify 的 Web 模块转发到 Pyro 使用的同一模块。两个方言从 `pagermaid.web.api` 导入的 `web_login` 是模块，从 `pagermaid.web.api.web_login` 导入的 `web_login` 是共享实例。`WebLogin()` 也能创建带独立登录状态和锁的实例。两类插件都通过同一个托管 Pyrogram 客户端访问当前账号。

```python
from pagermaid.web.api.web_login import web_login

async def initialize_account():
    await web_login.init()
    return web_login.has_login()
```

`has_login()` 返回 `bot.me is not None` 的结果。`init()` 在实例锁内重新检查它。如果需要启动，`connect()` 在客户端断开时获取授权状态。在客户端已连接时沿用该实例保存的状态。获得授权后，`init()` 读取账号身份，按需初始化客户端，最后等待 `load_all()` 执行加载与启动钩子。两个方言在同一个实例上并发调用时，后到的调用等待这次启动结束。旧插件显式调用 `await WebLogin.init_bot()` 时，每次都会运行一次 `load_all()`。

从读取身份到插件启动完成，发生错误或任务取消都会清除本次缓存的 `bot.me`，让下一次调用可以重试。这一阶段若抛出 SDK 的 `Unauthorized`，也会清除 `is_authorized`。检测到机器人账号时保留旧接口的 `SystemExit(0)` 行为。[旧版登录类](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/pagermaid/web/api/web_login.py) · [回放用例](../crates/app/tests/legacy_web_login.rs)

以下命令使用配套主程序、旧插件宿主和固定版 SDK。回放在临时目录中运行，通过本地应答模拟授权、撤销、重试和启动。

```sh
cargo build --locked -p rustmaid -p pagermaid-legacy-host -p pagermaid-compat-audit
cargo test --locked -p rustmaid --test legacy_web_login -- --ignored --nocapture
cargo test --locked -p pagermaid-legacy-host --test worker pyrogram_initialize_requires_an_acknowledged_parent_start -- --ignored --nocapture
cargo run --locked -p pagermaid-compat-audit -- --report web-login-surface.json
cargo run --locked -p pagermaid-compat-audit -- --archives ./snapshots --report web-login-declarations.json
```

以 `SessionConvert` 验证构建为基线，两个平台都找回了 Pyro 的 7 项和 Modify 的 6 项 `WebLogin` 类声明。两份 v1.5.14 清单都记录了类、`__init__`、`connect`、`has_login`、`init` 和 `init_bot`，Pyro 清单还记录了 `initialize`。两个方言也分别通过了模块导入检查。该次审计还将相邻的 `UserModel`、两个路由对象和三个 HTTP 处理函数列为缺失。

| 952 项旧框架声明 | Linux x86_64 | Windows x64 |
| --- | ---: | ---: |
| 精确匹配 | 654 → 667 | 646 → 659 |
| 调用形态有差异 | 36 | 44 |
| 未解析 | 262 → 249 | 262 → 249 |

两端的登录回放都匹配了 26 个预期动作。Pyro 和 Modify 并发调用共享实例时，加载钩子和启动钩子各执行一次。另用相同的模拟客户端驱动旧类和新实现，7 个状态与失败场景中的 28 个事件顺序一致。Linux 全工作区 225 项测试通过，0 项失败或跳过。严格接口审计返回 `1`，四份历史插件归档中的 521 项声明全部绑定，归档审计返回 `0`。[双平台报告与二进制哈希](../rust-tests/observed/web-login.json)

### 登录参数模型 `UserModel`

Pyro 和 Modify 插件均可通过 `from pagermaid.web.api.web_login import UserModel` 导入同一个 Pydantic 模型。构造签名是 `(*, password: str) -> None`。空字符串是有效的显式输入，带首尾空格的字符串会原样保留。省略 `password` 时，`ValidationError` 的字段路径为 `("password",)`，错误类型为 `missing`。传入 `None` 时错误类型为 `string_type`，按位置传参会抛出 `TypeError`。

以下回归通过 Rust 主程序的 `plugins` 命令在两个插件作用域中检查导入、签名、模型身份和模拟输入。[测试源码](../crates/app/tests/legacy_web_login.rs)

```sh
cargo test --locked -p rustmaid --test legacy_web_login user_model_requires_keyword_password_in_both_dialects -- --exact --include-ignored
```

本轮双平台审计各新增 2 个精确匹配，分别对应 Pyro 和 Modify 的 `UserModel`。952 项旧框架声明中，已解析数从 703 升至 705，缺失数从 249 降至 247。Linux 的精确匹配从 667 升至 669，Windows 从 659 升至 661。严格审计仍返回 `1`，归档声明审计返回 `0`，521 项历史监听声明全部绑定。Linux 全工作区 226 项测试全部通过。[双平台校验结果](../rust-tests/observed/user-model.json)

### 登录页 `get_web_login()`

Pyro 和 Modify 插件均可从 `pagermaid.web.api.web_login` 导入 `get_web_login`。它是无参数异步函数，`await get_web_login()` 返回 HTML 字符串。共享登录模块初始化时读取实例的 `pagermaid/web/html/web_login.html`，文件缺省时使用内置模板。之后编辑文件，当前模块仍返回首次读取的内容。若直接重新赋值 `web_login_html`，协程执行时会读到新值。

本地回归通过 Rust 主程序加载两个方言的插件，用内存 ASGI 请求检查旧路由的 Starlette `HTMLResponse`，逐字节核对响应正文、`Content-Type` 和 `Content-Length`。复现时，测试环境除固定版 SDK 外还需提供历史依赖 Starlette，CPython 3.10 对应 1.7.0，CPython 3.11–3.13 对应 1.10.0。[回归用例](../crates/app/tests/legacy_web_login.rs)

```sh
cargo test --locked -p rustmaid --test legacy_web_login get_web_login_serves_cached_html_in_both_dialects -- --exact --include-ignored --nocapture
```

Windows 和 Linux 上，两个插件方言分别用内置、自定义和空模板生成本地 HTML 响应，状态码、内容类型、字节长度及正文均与旧源码一致。内置页面正文为 7,762 字节。以 `UserModel` 构建为基线，每个平台仅新增这两个方言的 `get_web_login` 精确匹配。Linux 从 669 升至 671 项，Windows 从 661 升至 663 项。两端均有 707/952 项声明可解析，还有 245 项缺失。严格审计返回 `1`，归档声明审计返回 `0`，521 项全部绑定。Linux 全工作区 227 项测试通过。[双平台审计与 HTML 响应校验](../rust-tests/observed/get-web-login.json)

### 通行密钥登录页 `get_web_login_passkey()`

旧 Pyro 插件通过 `from pagermaid.web.api.web_login_passkey import get_web_login_passkey` 导入此无参数协程。`await get_web_login_passkey()` 返回模块初始化时读取的 HTML 字符串。模板路径是 `pagermaid/web/html/web_login_passkey.html`。修改磁盘文件后，已加载的模块继续使用缓存。若直接给模块属性 `web_login_passkey_html` 赋新值，下次执行协程时就会返回该值。合并版的 Modify 插件也可导入同一模块，独立 Modify v1.5.14 的清单没有这项声明。

回归使用上节的测试依赖，在内存中请求 `/web_login_passkey`，核对内置模板、带中文及 CRLF 换行的实例模板和空模板的 UTF-8 响应。[回归用例](../crates/app/tests/legacy_web_login.rs)

```sh
cargo build --locked -p rustmaid -p pagermaid-legacy-host
cargo test --locked -p rustmaid --test legacy_web_login get_web_login_passkey_serves_cached_html -- --exact --include-ignored --nocapture
```

Windows 和 Linux 的本地响应均为 HTTP 200，内容类型为 `text/html; charset=utf-8`。内置页面正文为 8,677 字节，与合并版逐字节一致。Pyro 的模块和函数各新增一项精确匹配，其中函数计入 952 项旧框架声明。两端的缺失数从 245 降至 244，Linux 的精确匹配从 671 升至 672，Windows 从 663 升至 664。该次快照中同模块其余五项为缺失。完整接口审计返回 1，四份插件归档的 521 项声明全部绑定。Linux 全工作区 228 项测试通过。[双平台报告与响应正文哈希](../rust-tests/observed/get-web-login-passkey.json)

## Web 控制台与账号登录

普通插件可在未安装 FastAPI 和 AMIS 的环境中加载。使用可选 Web 依赖时，`Web().init_web()` 可向 ASGI 应用注册兼容路由。常规查询和插件扩展使用 worker 会话。7 个管理操作和 5 个账号操作使用固定的 HTTP 方法和完整的 `/pagermaid/api/…` 路径，转交请求实际携带的原生 `token` 请求头或 `token_ck` cookie。ASGI 层校验绑定和来源，父端用同一份当前密钥快照检查密钥强度并验证凭据。默认值或去除首尾空白后不足 32 字节的密钥会在进入后台操作之前被拒绝。[ASGI 路由测试](../crates/legacy-services/tests/web_routes.rs) · [原生凭据和轮换测试](../crates/web/src/legacy/tests.rs)

二维码、口令和通行密钥登录均由 Rust 父进程的同一个账号会话处理。通行密钥通过受保护的 `GET /pagermaid/api/web_login_passkey` 获取选项，设备提交的断言由同一会话和数据中心发送给 Telegram。每个 challenge 最多提交一次，需要两步验证时沿用现有密码流程。离线测试覆盖并发、过期、断开和超时后的状态恢复。实际浏览器与 Telegram 对部署站点 origin 和依赖方标识（RP ID）的接受情况仍需线上验证。[账号状态机](../crates/app/src/account/lifecycle_tests.rs) · [通行密钥传输测试](../crates/telegram/src/account/passkey/tests.rs)

托管 Pyro 客户端也可以在当前登录请求中调用 `get_passkey_options`、`authorize_by_passkey` 和 `authorize_by_passkey_web`。读取选项、提交设备断言和提交两步验证口令分别要求匹配的 HTTP 方法和路径。父端要求口令时，原提交断言的请求只收到两步验证状态，口令由后续的 `POST /pagermaid/api/web_login_passkey_2fa` 提交。独立客户端沿用自身已建立的 SDK 连接。[托管客户端回归](../crates/legacy-services/tests/fixtures/managed_passkey.py) · [独立连接回归](../crates/legacy-services/tests/sign_in.rs)

父进程持有控制台监听套接字。工作进程在 `WEB_ENABLE` 关闭时调用 `Web.start()` 会返回 `None`，调用 `Web.stop()` 会设置本地 `shutdown_event`。早期冻结构建开启 Web 后调用这两个方法会抛出 `NotImplementedError`。当前版本通过本地受控请求操作同一实例的监听器。Pyro 和 Modify 的非交互二维码入口为 `sign_in_qrcode(client)` 和 `authorize_by_qrcode_web(client, password=None)`。两者要求当前实例的托管客户端和仍然有效的匹配请求。父端确认已授权后，适配器调用对应 SDK 的 `get_me()` 并返回其 `User` 对象。SDK 定向测试用内存 RPC 验证二维码、两步验证、错误口令及过期处理。[兼容入口](../crates/legacy-services/src/web_views/routes.rs) · [账号路由与 SDK 回归](../crates/legacy-services/src/web_views/account_login/tests.rs)

离线串接测试经 `Web().init_web()`、`LegacyConsole.forward` 和真实 Axum 鉴权路由调用账户后端替身。使用原生控制台登录签发的 cookie，5 个账户处理函数各成功调用一次。错误 token、跨源 cookie 和 worker 签发的 cookie 均返回 HTTP 403，后端总调用数保持为 5。该组 5 项定向测试全部通过，未连接 Telegram。[ASGI 绑定](../crates/legacy-services/src/web_views/routes.rs) · [原生转发](../crates/web/src/legacy.rs) · [父端凭据回归](../crates/web/src/legacy/tests.rs)

## `patchable(func)` 装饰器

旧 Pyro 和 Modify 插件从 `pyromod.utils` 或 `pyromod.utils.utils` 都能导入同一个同步函数 `patchable`。`patchable(func=callback)` 会在原对象上设置 `callback.patchable = True` 并返回该对象。位置调用和 `@patchable` 也有相同行为。标记期间不会执行回调。缺少参数、重复传入 `func` 或使用 `function=` 均会抛出 `TypeError`。[旧版源码](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/pyromod/utils/utils.py)

使用固定 SDK 和旧插件依赖，可运行以下回归。同一组输入还在两个平台的真实插件和三份历史源码中做了对照，覆盖同步函数、异步函数、可设置属性的非函数对象，以及设置属性失败时的异常。[回归用例](../crates/legacy-facade/src/tests.rs)

```sh
cargo test --frozen -p pagermaid-legacy-facade --lib tests::patchable_accepts_func_and_preserves_identity -- --exact --include-ignored --nocapture
```

每个平台有 4 条记录由调用形态不符转为精确匹配，对应两个导入路径和两个插件方言。Linux 的调用形态差异从 36 降到 32，Windows 从 44 降到 40。两端均有 244 项声明未解析。严格审计返回 `1`，归档审计返回 `0`，521 项历史声明全部绑定。[双平台审计与同输入对照](../rust-tests/observed/patchable.json)

## `patch(obj)` 装饰器

Pyro 和 Modify 的 `pyromod.utils.patch` 与 `pyromod.utils.utils.patch` 指向同一个同步函数。`@patch(Target)` 和 `@patch(obj=Target)` 都将扩展类自身带有 `patchable` 标记的方法安装到目标上，并返回扩展类本身。目标上原有的方法（包括继承的方法）保存为 `old<方法名>`。新增方法对应的旧值为 `None`。

同一组本地类也覆盖了重载：安装替换实现后，调用 `self.oldscore(5)` 仍能到达原方法。合并版通过函数的模块名和限定名识别重新加载的实现。独立 Pyro、Modify v1.5.14 在每次安装时都会重新保存当时的目标方法。Rust 版沿用合并版的重载行为。[合并版源码](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/pyromod/utils/utils.py) · [回归用例](../crates/legacy-facade/src/tests.rs)

```sh
cargo test --frozen -p pagermaid-legacy-facade --lib tests::patch_accepts_obj_and_retains_original_methods -- --exact --include-ignored --nocapture
```

Windows 和 Linux 的新宿主均使用同一组输入对照了历史源码。无论使用位置参数还是 `obj=`，装饰器均返回传入的扩展类，新增的 `added(6)` 均返回 `7`。在两个导入路径和两种方言中，4 条声明从调用形态不符转为精确匹配。Linux 的形态差异从 32 降至 28，Windows 从 40 降至 36。两端仍各有 244 项缺失，严格审计返回 `1`。归档审计返回 `0`，521 项历史声明全部绑定。Linux 全工作区 230 项测试通过。[双平台审计与调用对照](../rust-tests/observed/patch.json)

## Pyro 的消息反应过滤器

从 `pyromod.utils.mod_filters` 导入的 `reacted_filter(_, __, m)` 是无返回注解的异步函数，参数 `m` 的注解指向 `pagermaid.enums.Message`。`reacted` 由 Pyrogram 的 `filters.create(reacted_filter)` 创建。它绑定第一个参数，对插件公开 `(__, m)`。

```python
from pyromod.utils.mod_filters import reacted, reacted_filter

async def check_reactions(client, message):
    direct = await reacted_filter(_=reacted, __=client, m=message)
    bound = await reacted(__=client, m=message)
    return direct, bound
```

两种调用都在 `await` 时读取一次 `m.reactions`。值为 `None` 时返回 `False`，空列表和其他非 `None` 值均返回 `True`。缺少 `reactions` 属性会在 `await` 时抛出 `AttributeError`。缺少参数、重复传入 `m` 或使用未声明的关键字会在创建协程之前抛出 `TypeError`。回归还通过 `@raw_listener(reacted)` 检查消息分派。[旧版源码](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/pyromod/utils/mod_filters.py) · [回归用例](../crates/legacy-facade/src/tests.rs)

```sh
cargo test --frozen -p pagermaid-legacy-facade --lib tests::reacted_filter_accepts_historical_arguments -- --exact --include-ignored --nocapture
```

Windows 和 Linux 均用 16 种消息输入比较了 160 次调用，并核对 17 种非法传参。新宿主与旧 Pyro 和合并版的返回值、异常类型及抛出时机一致。宿主使用隔离的插件模块作用域，实测 `inspect.getmodule(reacted_filter)` 返回 `None`，函数的全局字典属于兼容适配模块。每个平台只有这两条 Pyro 声明从形态差异变为精确匹配，Linux 的调用形态差异从 28 降至 26，Windows 从 36 降至 34。尚有 244 项声明未解析，严格审计返回 1。两端归档审计均返回 0，521 项历史声明全部绑定。Linux 全工作区 231 项测试通过。[双平台审计与调用对照](../rust-tests/observed/reacted-filter.json)

## 已解析接口的调用形态

上一份双平台完整基线在 952 项声明中解析了 708 项，另外 244 项未解析。已解析项中，Linux 有 26 条调用形态差异，Windows 有 34 条，两端合计涉及 25 个不同接口路径。本批使用相同输入在旧源码和新工作进程中验证这些路径。后续恢复的声明按功能做定向回归，本轮冻结构建的逐项结果见本文开头。[基线记录](../rust-tests/observed/reacted-filter.json)

| 接口 | 检查的插件调用 |
| --- | --- |
| Pyro `Conversation` | 直接构造与客户端工厂、显式 `await`、`async with`、重入冲突、取消与退出后的清理 |
| Pyro、Modify 的 `CommandHandler` | 直接调用、取得或替换 SDK 回调、按各方言传参、子命令注册和消息分派 |
| `pyromod.listen` 客户端及 Pyro 分派器 | 客户端构造与包的重导出、分组、插入顺序及原 SDK 方法 |
| `Permission` 和三个 `QRCodeWeb*` 异常 | 必填参数、位置与关键字调用、字段内容及异常继承行为 |
| `CommandHandlerFunc` 和 `CommandHandlerDecorator` | 在各平台原生 `typing.NewType` 上检查参数绑定、对象身份和错误类型 |

`pyromod.utils.conversation.Conversation.__aenter__(self)` 是真正的异步方法。调用时创建协程，执行到 `await` 时才解析对端地址。显式调用和上下文管理器都返回正在使用的会话对象。合并版对同一聊天实行独占，并在退出时释放登记。下面两条路径可以依次进入同一聊天。[会话回归](../crates/legacy-facade/tests/pyro_conversation.rs)

```python
from pyromod.utils.conversation import Conversation

async def check_session(client, chat_id):
    conv = client.conversation(chat_id)
    async with conv as active:
        assert active is conv
    assert await Conversation.__aenter__(self=conv) is conv
    await conv.__aexit__(None, None, None)
```

Pyro 的异步命令回调接受 `handler(client, message)`，Modify 接受 `handler(context)`。回归使用两组父子命令和固定事件，同时核对触发顺序、回调参数、返回结果，以及错误是否在执行回调前抛出。[命令处理器回归](../crates/legacy-facade/tests/command_handler.rs)

## 旧版基线

基线源码使用 Git 修订 `12727dc2ca29df4e5285cf7760dfc30bf6e02c86`。2026-12-21 在 Windows 11 x64／CPython 3.13.15 和 Ubuntu 24.04 WSL2 x86_64／CPython 3.10.22 上从该修订重新构建并运行。两端使用 Zig 0.13.0、TeamPGM Pyrogram 2.0.155.dev10 和 Telethon 1.45.0，两个 SDK 都是 TL layer 233。旧版驱动从该修订的独立 Git 归档运行，也可用 `git show 12727dc2ca29:tests/run.py` 阅读。应用、会话和插件目录均为测试专用。逐模块用例数、跳过原因、扩展指纹与各次运行结果见记录。[基线数据](../rust-tests/baseline.json)

| 测试入口及覆盖 | Windows | Ubuntu |
| --- | --- | --- |
| `tests/run.py`，设置 `PAGERMAID_TEST_CATALOG_DIR`。32 个模块涵盖 SDK 视图、分派、权限、前缀、插件重载、话题、内置命令、Web、会话和存储恢复、本地构建、启动器及短时负载。 | 两轮各 250 项通过、1 项跳过、1 项失败。首轮启动器重启超时 45 秒，第二轮 Web 测试的离线守卫拦截了 Windows 平台探测。两个用例各自在另一轮通过，原设置下单独复测分别用时 15.181、17.059 秒并通过。 | 250 项通过，2 项跳过，退出 0。跳过的分别为 Windows 可执行文件替换和需要 Python 3.11+ `tomllib` 的构建清单检查。 |
| `tests/unified/catalog_check.py --archives DIR`。解析四个 ZIP 的导入与装饰器，在同一进程内加载 311 个单条导入的模块和两个原样回调。 | Pyro 156/156 个导入、186/186 个声明，Modify 155/155 个导入、335/335 个声明。四个预期 RPC 全部通过。 | 同样的 313 个模块全部加载，311/311 个导入、521/521 个声明和四个 RPC 全部通过。 |
| `tests/unified/surface_check.py`。检查声明、SDK 导出、调用签名、SQLite 共享、权限名称及 SDK 选择。 | 首次运行退出 2，Pyrogram 导入时 `platform.uname()` 回退到 `ver` 子进程，被离线守卫拦截。原命令随后复测通过。在隔离副本中按旧版目录审计的做法先缓存平台信息、再启用守卫，也能通过。 | 对比仓库内的 Windows 快照退出 1，两个 `old__init__` 的默认设备名、系统版本随操作系统和 Python 版本变化。在本机重新测量两个固定的 v1.5.14 源码后通过。 |
| `tests/compat/test_legacy_api.py`、`tests/legacy_plugins/test_decorators.py`、`tests/unified/surface_cases.py`。检查扫描器能发现缺失名称、装饰器别名和不兼容的调用。 | 分别 2、3、8 项通过。 | 分别 2、3、8 项通过。 |

按各自平台比较时，两端均能解析 952/952 个声明、1,342/1,342 个 SDK 符号，6 处签名变化均为增量，6 项角色检查通过。目录统计覆盖静态导入和参数绑定。已执行的已发布插件是上面的两份。回放检查离线调度及出站请求。真实账号授权、线上 Telegram 交互和长时压力需要独立验收。[旧版长时验证记录](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/docs/verification.md) · [API 清单](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/tests/unified/surface.md) · [目录审计](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/tests/unified/catalog/README.md)

### Reloading plugins

The owner command is **`-reload`**, using the instance's configured command
prefix. With a name (`-reload example`), reload just that installed plugin
when possible. With no argument, request a full plugin-generation reload,
including lifecycle hooks. The Telegram account process itself is not
restarted. No second command is needed after `apt install`, `apt update` or
`apt remove`: the package mutation goes through the same activation service.
Use the distinct `-restart` command to restart the application.
This is also different from `-update`, which updates RustMaid itself.

The upstream [Pyro command](https://github.com/TeamPGM/PagerMaid-Pyro/blob/35fff9bd735c0bc07f524133e19029cea6821058/pagermaid/modules/reload.py)
and [Modify command](https://github.com/TeamPGM/PagerMaid-Modify/blob/96b7e623bb036e7f193debd30c85d6c8b2a8aaf0/pagermaid/modules/reload.py)
both call their full `reload_all()` helper without reading a plugin-name
argument. RustMaid restores that **standalone, no-argument command**; the
targeted form is an extension. A compatible running Legacy Worker can import a
fresh plugin generation in the same interpreter.

The Rust parent owns a reversible package change and validates the new routes
before accepting it. With a supporting Legacy Worker, eligible single-file
commands can be installed, refreshed, updated or removed in the same process.
The old and new callback IDs are different: a packet that held an old route
cannot accidentally run the new code. A successful targeted change does not
run unrelated global reload hooks. An unacknowledged change is not success.

This is a bounded optimization, not general Python module reloading or a
security sandbox. The worker must prove both that the old owner can be retired
and that candidate initialization is safe. Opaque callbacks that were
already invoked, raw SDK listeners, background resources whose owners are
uncertain, startup hooks, cross-plugin imports and ambiguous packages can
require the existing generation-replacement path. Old workers also keep
their existing behavior. Catalog provenance, attachment authorization and
checksums are still checked by the original installation paths.

For a reproducible local comparison, use the paired real-app/real-worker
replays under `rust-tests/bench/`. `plugin-reconcile.py` uses a loopback
catalog, synthetic plugins and fake Telegram events. `plugin-unload.py`
exercises a pending unrelated publish during removal and
`plugin-unload-fallback.py` checks a late Telethon listener and timer.
The benchmarks measure commands after initial startup, not Internet latency.

### Full reload without replacing the interpreter

The standalone `-reload` still means **reload all installed plugins**, not update
the application or just refresh its visible list of commands. If the complete
healthy Python inventory contains only supported flat, bounded modules and the
worker supports the transaction, RustMaid stages *every* candidate in new module
scopes, validates the whole routing table, and swaps it together. Even unchanged
handlers get fresh identities. A stale callback never starts running the new
plugin by mistake.

For other inventories, the app builds a complete replacement generation. Current
app/worker pairs share the running interpreter for explicit reloads, including
the full fallback of a named reload and the SDK's `await reload_all()`. Packages,
hooks, scheduled jobs and mixed native/Python inventories use normal discovery.
Reload-pre runs before import. The app validates the new table and awaits
load-success before publication. Packets already in progress keep their old SDK
clients and RPC endpoint until they finish. Retirement cancels that generation's
asyncio tasks, runs its shutdown hooks, and closes its loop and storage.

Each full generation has a dedicated asyncio thread. Imported third-party
libraries and process-wide Python state survive reload. Plugins that allocate
their own threads or process-global resources should release them in their
lifecycle hooks. For plugins that require Python's main thread (for example,
to install OS signal handlers), start the app with
`PAGERMAID_LEGACY_GENERATIONS=0` to select the single-generation worker.
Older workers, forced process retirement and crash recovery also use a fresh
process. Package installation/removal retains its own activation policy.

To time the routed command with actual hooks, run
`python rust-tests/bench/global-reload.py APP WORKER --lifecycle`.
The replay checks every command, verifies hook order, records each worker PID
and times the interval between callbacks around the final acknowledgement.
Omit `--lifecycle` to measure the bounded-listener path.

A full worker replacement still validates Python syntax and encoding before
running plugin bodies. If every enabled entry in that batch is a single file
whose backend is already explicitly recorded, it need not walk every syntax
tree a second time to infer dialect and distinguish entrypoints from helper
modules: both decisions are already fixed. A package or even one unpinned
entry keeps the complete classification for the whole batch. This shortens a
phase of the cold path without skipping user hooks or either SDK's checks.
