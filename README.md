# PagerMaid

一个 Telegram 账号运行一个 PagerMaid 实例。把 PagerMaid-Pyro 和 PagerMaid-Modify 的插件放进同一个 `plugins/` 目录，它们共用登录会话、配置、权限、数据库、定时任务和 Web 管理页面。

C++17 核心按更新类型、命令和优先级索引处理器，同时负责命令参数解析、依赖注入和插件文件发现。Python 运行旧插件和 SDK 回调。Pyrogram 管理 Telegram 连接，Telethon 插件仍可使用自己的事件构造器、原生消息和请求对象，适配层通过同一账号执行请求。

## 运行

需要 CPython 3.10 或更高版本、Git，以及构建本机扩展所用的 C++17 编译器。在项目根目录执行：

```sh
python -m venv .venv
. .venv/bin/activate
python -m pip install -r requirements.txt
python build.py
cd build/PagerMaid
./bin/pagermaid
```

Windows PowerShell 可用 `.\.venv\Scripts\Activate.ps1` 激活环境，进入发布目录后运行 `.\bin\pagermaid.exe`。第一次启动会生成 `data/config.yml` 并退出。填写配置后再启动一次，按原来的方式登录 Telegram。

开发时可在源码目录运行 `python build.py --native-only` 后直接用 `python -m pagermaid` 启动。请用目标平台的解释器构建本机二进制。编译器路径与便携工具链见 [本机构建说明](tools/native_build.md)。

## 使用旧插件

- 将两个版本的旧插件文件直接放在同一个 `plugins/` 下。启用文件使用 `.py`，停用文件沿用 `.py.disabled`。插件自己的第三方依赖装在同一虚拟环境中。
- 内置命令和没有重名的插件命令都支持当前启用的前缀。两套插件可以同时订阅同一条 Telegram 更新。
- 程序根据插件来源、导入和回调约定选择 SDK 接口。少数仅在运行时决定调用哪个 SDK 的插件，可在 `data/plugin_dialects.json` 中用文件名（不含扩展名）指定，例如 `{"my_command": "modify"}`。这项设置只影响该插件。
- 遇到两个插件有同名命令，默认逗号选择 Pyro 插件，减号选择 Modify 插件。自定义前缀时可写明插件类型，例如先把前缀设为句点，再用 `.pyro:命令` 或 `.modify:命令`。在两类插件都有同名 sudo 命令时，用 `/pyro:命令` 或 `/modify:命令` 选择目标。权限仍由对应插件的过滤器和实例策略决定。
- 迁移现有实例前先停旧进程，保留该账号的完整 `data/`、`plugins/` 和自定义语言文件。合并两份插件目录时，先核对同名文件；两个不同插件不能占用同一路径。需要旧 Redis 插件的实例，再安装 `requirements-legacy-redis.txt`。

一个新插件可以直接使用共享命令接口。例如 `plugins/hello.py`：

```python
from pagermaid.listener import listener

@listener(command="hello", description="发送问候")
async def hello(message):
    await message.edit("你好")
```

## 修改命令前缀

初始前缀为减号 `-`、英文逗号 `,` 和中文逗号 `，`。例如 `-help`、`,help`、`，help` 均能调用帮助。账号本人可以在聊天中修改整套程序的前缀：

| 输入 | 结果 |
| --- | --- |
| `-prefix` | 显示当前前缀 |
| `-prefix add .` | 在默认前缀上增加句点 |
| `-prefix set .` | 将前缀改为句点；下一条帮助命令用 `.help` |
| `.prefix add #` | 同时支持 `.` 和 `#` |
| `.prefix remove #` | 移除 `#`，继续使用 `.` |
| `.prefix reset` | 恢复 `-`、`,`、`，` |

每一步都用**当时生效**的前缀。修改即时作用于两种插件的具名命令和子命令，并随实例保存。插件自行编写的文本匹配规则仍以其原始表达式为准。

## 话题群

旧插件在话题里处理命令时，往**同一个群**发送消息，如果没有指定话题，程序会沿用这条命令的话题。Pyrogram 和 Telethon 插件都适用，包括文本、媒体、相册、转发以及从该回调创建的异步任务。每条更新独立保存群和话题 ID，因此两个话题可以同时使用同一个插件。

插件明确选择另一个话题、General 或一条回复目标时，以插件的选择为准。发往其他聊天、私聊及没有命令上下文的后台发送沿用原有行为。

## 长时间运行

控制台和 Web 登录共用一套连接监测。授权完成后，程序探测主连接并检查更新处理器是否仍在推进。慢插件有独立的执行预算，取消一个插件任务不会关闭机器人。压缩备份、恢复和读取长日志等磁盘操作在事件循环之外进行。

如果插件阻塞了整个 Python 事件循环，独立的 C++ 线程可以在心跳超时后重启同一实例。能确认是哪个外部单文件插件导致卡死时，下一次启动会暂时隔离该版本 15 分钟。修复代码后可以立即执行 `reload`；保留原代码时，15 分钟后再执行 `reload`。聊天安静不会触发重启。

- 使用 `,status health` 或 `-status health` 查看连接状态、更新队列和处理器数量。Web 管理接口 `GET /pagermaid/api/health` 提供等待任务和隔离插件详情。
- `data/watchdog-restarts.jsonl` 保留最近 16 次自动重启的时间和原因。普通日志位于 `data/pagermaid.log.txt`。
- 旧配置自动采用默认值：事件循环心跳超时 60 秒；被动回调预算 120 秒；主动命令预算 3600 秒。连接探测间隔 60 秒，单次超时 15 秒，连续失败 3 次后尝试恢复。可在 `data/config.yml` 的 `health` 段调整并重启实例。

## 实例管理

两类插件的登录、注销和代理由主程序统一管理。Modify 的客户端视图将实体信息缓存在内存中，两类插件只使用一份账号会话。Web 登录入口共用后台认证，监听非回环地址时需要设置非默认的 `WEB_SECRET_KEY`。旧版统计中的模拟广告点击已移除。

## 验证

在源码根目录运行下面的命令。混合运行测试使用一个临时工作目录和一个事件循环，不连接线上 Telegram。它通过实际注册的回调检查 Pyro 和 Modify 插件的消息、客户端、命令前缀和重载行为。发布目录和源码目录使用相同的程序入口。

```sh
python tests/run.py
```

[验收记录与复测命令](docs/verification.md)包含混合插件、话题并发、前缀持久化、长时间压测和卡死恢复的证据。

原始兼容基线是 TeamPGM 的 PagerMaid-Pyro 和 PagerMaid-Modify v1.5.14。许可证与来源见 [NOTICE.md](NOTICE.md)。
