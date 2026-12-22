# Building the ping component

In a fresh instance, sending `,ping` edits the message to `Pong!`. Once this component is installed, its `ping` command takes precedence and replies with `pong`. Copy the manifest and built component together into `plugins/ping/` on Linux or Windows. The guest uses the `pagermaid-plugin-sdk` crate and the v1 ABI. [Guest implementation](src/lib.rs)

Run from the repository root with Rust and the Wasm target installed.

```sh
rustup target add wasm32-unknown-unknown
cargo build --release -p pagermaid-example-ping --target wasm32-unknown-unknown
cargo run -p pagermaid-plugin-sdk --features pack --bin pagermaid-plugin-pack -- target/wasm32-unknown-unknown/release/pagermaid_example_ping.wasm examples/ping/plugin.wasm
cargo test -p pagermaid-wasm
```

If Cargo uses a custom target directory, substitute it for `target/` in the pack command. The compiler produces a core module with WIT metadata. The packer turns that module into the component consumed by Wasmtime. The runtime integration test prefers the locally packed component and verifies its reply and forum topic. A clean checkout uses a [prebuilt test component](../../crates/wasm/tests/fixtures/ping.wasm) compiled from this source.

## Publishing an apt source

Serve a directory over HTTPS with `list.json` at its root. For a component named `ping`, serve its original `ping/plugin.toml` and `ping/plugin.wasm` alongside the index. Each entry's name and version must match its manifest. Hash the exact bytes served to clients. For example, from the directory containing `ping/`:

```sh
manifest=$(sha256sum < ping/plugin.toml)
component=$(sha256sum < ping/plugin.wasm)
jq -n --arg manifest "${manifest%% *}" --arg component "${component%% *}" \
  '{list:[{name:"ping", version:"0.1.0", des:"Reply with pong.",
           manifest_sha256:$manifest, wasm_sha256:$component}]}' > list.json
```

Owners add a source with `,apt source add URL`. The same index can also list historical packages in their existing format. Search, installation and updates use the package name.
