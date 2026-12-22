# RustMaid 主程序验证

本轮插件管理与应用更新验收中，Linux 全工作区通过 410 项。后续构建复测了来源安装、CLI 入口、发行包更新和日志回归。Windows 全工作区共 403 项，全部完成。首轮通过 402 项。真实发行包升级用例因解释器上级目录可被其他账号改写而拒绝继续，改用同版本 CPython 和相同的 wheel 清单，在私有目录重跑后通过。两端均无跳过项。会话、配置和插件保留、归档回装、离线分享以及目录别名启动均有单独记录。[本轮验收](../rust-tests/observed/unified-apt.json) · [兼容说明](rust-compatibility.md#当前版本实测)

下表记录改名前的冻结构建，其源码 SHA-256 前缀为 `d2748fd9`。Linux 全工作区通过 **300 项测试**，Windows 通过 **7 项指定回归**。两个平台各自核对了 952 项历史接口声明，并按原调用方式验证了四份插件归档中的监听器声明。[最终兼容审计](rust-compatibility.md#最终兼容审计)

| 平台 | 严格匹配 | 已解析但调用形态不同 | 未解析 | 归档监听声明绑定 |
| --- | ---: | ---: | ---: | ---: |
| Windows | 920 | 2 | 30 | 521/521 |
| Linux | 916 | 6 | 30 | 521/521 |

早期发行候选版的产品源码 SHA-256 前缀为 `cb1a3cb8`。该版本在 Linux x86_64 的完整工作区验收中通过了 **204 项测试，0 项跳过**。该轮显式启用了真实 SDK、同更新观察和长运行用例。独立子进程工具另通过 13 组通信与故障恢复检查，包括 32 个回调槽占满时的心跳与子进程回收。[早期 Linux 运行收据](../rust-tests/observed/linux.json) · [子进程用例](../crates/legacy-client/tests/subprocess.rs)

## 默认发行包（早期候选版）

在 Linux x86_64 上，使用空环境和 `PATH=/nonexistent` 启动基础二进制，依次创建临时实例、安装编译好的 Rust 插件并回放一条论坛消息。整个过程无需解释器，`ldd` 的依赖表中没有 `libpython`。另一轮验收将 release 二进制、ELF 加载器、三个系统库和插件复制到全新的根文件系统，在独立网络命名空间中再次执行。根目录内的 Python 解释器、库和源码文件计数为 **0**，话题回复通过。[无 Python 环境验收脚本](../rust-tests/check-no-python.sh)

第一轮实际输出如下。

```text
Installed ping
{"action":{"chat_id":-1000000000901,"extra":{"topic_id":17},"message_id":4,"op":"reply","text":"pong"},"type":"action"}
```

Windows x64 的 MSVC release 另有独立的源码和二进制指纹记录。180 项常规工作区用例与另行启用的 20 项用例全部通过，16 项命令行与标准输入输出检查也通过。原生模式运行时加载的 Python DLL 为 0，Python 或兼容宿主子进程为 0。可选宿主加载了 `python313.dll`。Windows 的四条混合输入和 Linux 产生完全相同的 876 字节输出。一次 Windows 冷启动曾超时，新解压归档并离线安装依赖后，按原超时设置复测通过。[Windows 运行收据](../rust-tests/observed/windows-release-replay.json)

## Python 源码口径

按预算检查的口径，每行去掉首尾空白后，跳过空行及以 `#` 开头的行。历史提交 `12727dc2ca29` 的三个运行时包共有 **194 个文件、16,421 行**。当前工作树的三个 Python 运行时文件均位于 `compat/python/`，由可选宿主在编译时嵌入。基础二进制的 Cargo 依赖图中没有 PyO3。[适配源码](../compat/python/) · [预算检查](../crates/legacy-host/tests/python_budget.rs)

| 文件 | 用途 | 早期候选版 `cb1a3cb8`（行） | 当前工作树（行） |
| --- | --- | ---: | ---: |
| `sdk.py` | SDK 协程适配 | 134 | 119 |
| `glue.py` | 监听与对话适配 | 88 | 111 |
| `async_bridge.py` | 异步服务适配 | 59 | 70 |
| **合计** | 预算上限 300 行 | **281** | **300** |

早期候选版另有 11 个独立的 Python 开发夹具文件，共 577 行，包含审计探针和原样样本。该版 Linux 可选兼容包离线提供 26 个第三方 wheel，Windows 可选包提供 25 个。两套归档都在新建虚拟环境中完成离线安装和 `pip check`。

## 三套插件

同一个 Rust 进程和一个可选兼容宿主加载两个未经改动的历史插件，以及通过 WIT v1 构建的原生组件。四条输入产生五次预期操作，包含原生 RPC 对象、编辑消息的实体、过滤入站命令和论坛话题回复。独立用例还将一条相同的更新交给三类普通监听器，核对两个 Python 回调收到各自 SDK 的真实对象，并核对 Wasm 回调产生的唯一操作。[输入、输出与来源](rust-compatibility.md) · [同一更新的三个观察者](../crates/app/tests/mixed_observers.rs)

固定归档中实际出现的 186 个 Pyro 监听声明和 335 个 Modify 监听声明全部在新宿主中绑定成功。335 个 Modify 调用也分别通过了两个原生 Telethon 事件构造器的形参检查。绑定测试只传入惰性占位参数，两个发布插件的正文执行由上述回放单独验证。[逐项声明报告](../rust-tests/observed/linux-declaration-bindings.json.gz)

历史接口审计分别报告导入目标、调用和对象形态、SDK 类型身份及完整框架名称清单。能解析一个名称，只证明这个导入成功。详细报告保留未实现的旧接口和各平台之间的差异。[兼容审计工具](../crates/compat-audit/README.md)

## 压力与恢复

离线长运行用例通过命令行入口向两个连续运行的进程送入 30,066 条更新。它核对 1,264 个动作的聊天、消息 ID、话题、文字和次数，其中原生组件回复 986 次，组件停用期间内置命令回复 240 次。重载、停用、启用各执行 12 次，第二个进程读取第一个进程写入的前缀。另用已打包的 Linux release 可执行文件在独立网络命名空间中按时间分发相同流量，固定候选版在 300.006 秒内完成全部核对。[压力用例](../crates/app/tests/soak.rs)

另一个真实进程用例暂停旧插件宿主的事件循环，等到 Rust 主程序给出原生命令的回复后才恢复宿主。备份测试使用临时 SQLite 数据库和进程中断点，检查包含 WAL 中已提交数据的快照、失败回滚和同一实例的排他锁。[宿主停滞用例](../crates/app/tests/frozen_worker.rs) · [备份测试](../crates/backup/src/tests.rs)

## 离线延迟和内存

在 i7-12700F 上顺序测量了 `cb1a3cb8` 的 Linux 和 Windows 优化发行包。计时从写入一条更新开始，到读到该条更新的最后一个动作为止。3 轮测量每轮先预热 25 次，再取 200 个循环。下表列出额外注册 500 个无关处理器时的结果，不含 Telegram 网络等待。

| 平台及场景 | 有回复的样本数 | p50 | p95 | 每轮结束时驻留内存的中位数 |
| --- | ---: | ---: | ---: | --- |
| Linux 仅原生 `ping` | 600 | 0.249 ms | 0.336 ms | 主程序 24.45 MiB |
| Linux 混合 `get_status`、`hl`、`ping` | 1,800 | 1.745 ms | 2.299 ms | 主程序 27.33 MiB，兼容进程 120.43 MiB |
| Windows 仅原生 `ping` | 600 | 0.373 ms | 0.485 ms | 主程序 21.31 MiB |
| Windows 混合三个命令 | 1,800 | 1.685 ms | 1.959 ms | 主程序 23.06 MiB，兼容进程 129.20 MiB |

每个平台均验证了 8,172 个预期动作。Linux 记录进程 RSS，Windows 记录工作集。完整记录列出了默认注册表、每类命令的分位数、内存峰值和各可执行文件的 SHA-256。[测量方法](../rust-tests/replay-performance.md) · [Linux 原始样本](../rust-tests/observed/replay-bench-linux-rc-cb1a3cb8.json.gz) · [Windows 原始样本](../rust-tests/observed/replay-bench-windows-rc-cb1a3cb8.json.gz)

## 复现

在工作区根目录构建基础程序和与当前 CPython 匹配的兼容宿主，按照安装说明准备两个固定 SDK。基础程序的普通构建入口为 `cargo build --release -p rustmaid`。下列工作区验收会覆盖可选宿主，因此需要相应的 Python 开发环境。[安装说明](../INSTALL.md)

```sh
cargo build --locked -p rustmaid -p pagermaid-legacy-host
export PAGERMAID_REVIEWED_PLUGINS="$PWD/build/verified-plugin-samples"
bash rust-tests/prepare-samples.sh ./snapshots "$PAGERMAID_REVIEWED_PLUGINS"
export PAGERMAID_TEST_PING="$PWD/crates/wasm/tests/fixtures/ping.wasm"
export PAGERMAID_LEGACY_HOST="$PWD/target/debug/pagermaid-legacy-host"
export PAGERMAID_TEST_LEGACY_HOST="$PAGERMAID_LEGACY_HOST"
cargo test --locked --workspace --no-fail-fast -- --include-ignored
cargo test --locked -p pagermaid-legacy-host --test python_budget -- --nocapture
```

上例的 `./snapshots` 是本地固定插件归档目录。Windows 可以用 PowerShell 样本准备脚本并将宿主路径指向 `.exe`。[Linux 样本准备](../rust-tests/prepare-samples.sh) · [Windows 样本准备](../rust-tests/prepare-samples.ps1)

设置 `PAGERMAID_SOAK_SECONDS=300` 可将同样的更新和重载分布在五分钟内。用 `PAGERMAID_TEST_PING` 指向已构建的 `ping` 目录或组件文件，可用 `PAGERMAID_TEST_LEGACY_HOST` 指定混合用例的兼容宿主。`PAGERMAID_TEST_APP` 允许这两项用例直接检查已经打包的主程序。这里的 Telegram 测试使用受控的本地输入和预期请求。真实账号授权和多日在线运行需要单独验收。验证主机没有 Docker 引擎，因此本记录未实测 Docker 镜像构建。[历史行为对照](verification.md)
