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
