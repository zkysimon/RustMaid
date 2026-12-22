# Building the ping component

This package answers the registered `ping` command with a reply containing `pong`. The [guest implementation](src/lib.rs) uses the `pagermaid-plugin-sdk` crate. The manifest and built component can be copied together into `plugins/ping/` on Linux or Windows.

Run from the repository root with Rust and the Wasm target installed.

```sh
rustup target add wasm32-unknown-unknown
cargo build --release -p pagermaid-example-ping --target wasm32-unknown-unknown
cargo run -p pagermaid-plugin-sdk --features pack --bin pagermaid-plugin-pack -- target/wasm32-unknown-unknown/release/pagermaid_example_ping.wasm examples/ping/plugin.wasm
cargo test -p pagermaid-wasm
```

If Cargo uses a custom target directory, substitute it for `target/` in the pack command. The compiler produces a core module with WIT metadata. The packer turns that module into the component consumed by Wasmtime. The runtime integration test prefers the locally packed component and verifies its reply and forum topic. A clean checkout uses a [prebuilt test component](../../crates/wasm/tests/fixtures/ping.wasm) compiled from this source.
