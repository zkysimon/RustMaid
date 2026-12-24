# RustMaid 验证

在仓库根目录使用匹配的 Rust 工具链、CPython 开发环境和两个锁定的 Python SDK 运行工作区测试。测试环境不能使用实际账号的配置或会话。

```sh
cargo build --locked -p rustmaid -p pagermaid-legacy-host
cargo test --locked --workspace --no-fail-fast
```

需要发布环境的用例以及真实 worker、Python ABI 检查由[构建工作流](../.github/workflows/build.yml)显式运行。[打包脚本](../utils/package.sh)在临时目录验证内置 ping 和两种 SDK 的注册。镜像烟雾测试不连接 Telegram，检查两个 Python 插件可加载并保留实例挂载。

- [离线插件回放](rust-compatibility.md#运行回放)：在同一 Rust 实例用 Pyro 和 Modify 原样处理消息，对比合成输入和 4 个预期请求。
- [旧 SDK 兼容审计](../crates/compat-audit/README.md)：能够导入不代表所有行为等价；注意报告中的未实现项。早期版本的原始运行记录存放在 [observed/](../rust-tests/observed/)。
- [重载性能](../rust-tests/bench/README.md)：在实际插件集合及匹配的 Python 环境上复测，不套用旧版原生组件测量结果。

离线检查首次安装、凭据校验、二维码尺寸、手机号重试和两步验证流程。

```sh
cargo test --locked -p rustmaid --bin rustmaid instance::tests
cargo test --locked -p rustmaid --bin rustmaid setup::tests
cargo test --locked -p rustmaid --bin rustmaid terminal
cargo test --locked -p pagermaid-web
bash rust-tests/test-pagermaid-discovery.sh
bash rust-tests/test-quick-install.sh
bash rust-tests/test-docker-engine.sh
```

终端授权测试使用模拟 Telegram 响应。Bash 测试在 Linux 上使用临时目录和模拟的 Docker 安装脚本、Docker 命令、systemctl、下载服务及发行包。一键安装测试还需要 Python 3 和 util-linux 的 `script`。可将 `RUSTMAID_TEST_CPYTHON_ARCHIVE` 和 `RUSTMAID_TEST_COMPOSE` 分别设为当前架构对应的独立 CPython 归档和 Compose 插件绝对路径，验证真实文件的校验及安装流程。Docker 菜单在标准输入、输出均为终端时使用交互模式，自动化或管道环境会使用 `compose run -T`。
