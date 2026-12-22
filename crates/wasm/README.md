# RustMaid component packages

An installed native plugin lives in `plugins/<id>/`. The directory contains `plugin.toml` and a WebAssembly **component** named `plugin.wasm`. The [ping example](../../examples/ping/) builds this package. The Rust SDK and Wasmtime host generate bindings from the same [versioned WIT world](../plugin-sdk/wit/plugin.wit).

```toml
id = "ping"
version = "0.1.0"
api_version = "1.0.0"
commands = ["ping"]
events = []
capabilities = ["reply"]
```

The ID starts with an ASCII lowercase letter and may contain lowercase letters, digits, underscores, and hyphens (64 bytes maximum). Use a SemVer release string for `version`. The exported component identity must exactly match the manifest's ID and version. The three lists default to empty. Duplicate entries and unknown fields or capabilities are rejected. The manifest limit is 32 KiB and the component limit is 8 MiB.

Command registrations contain canonical names without prefixes. Ordinary event registrations accept exact kinds such as `message` and `edited`, `messages` for both, and `*` or `raw` for any kind. A wildcard subscription and permission to read the raw Telegram payload are independent.

## Host integration

- `Metadata::load(path)` reads the manifest. `Plugin::load(path)` also compiles, links, instantiates, and verifies the component. Both accept a package directory or its `plugin.toml`. A staging directory may be named independently of its manifest.
- Treat a locally approved manifest's initial capabilities as grants when calling `load`. For packages from a catalog, pass the operator-approved set to `Plugin::load_with_grants(path, grants)`. Each host import checks the capability in the current manifest.
- Register `plugin.metadata().commands` and `.events` with the account router. After the router resolves the prefix and aliases and checks permissions, call `dispatch_command(canonical_name, &event)` or `dispatch_event(&event)`. The original event text reaches the guest. For standalone hosts, `dispatch(&event)` matches a registered command directly after `-`, `,`, `，`, or `.` in outgoing messages and edits. For example, `,ping` invokes the sample component. Other input goes to the ordinary observer.
- All dispatch methods return `anyhow::Result<Vec<pagermaid_model::Action>>`. The account host executes those actions. `reply`, `edit`, and `delete` target the triggering message. `send` targets the chat. All preserve the topic in `extra.topic_id` when present.
- `reload(&mut self)` validates a replacement against the existing ID and capability grants before replacing the compiled component and metadata. A failure preserves the running plugin. Publish updated registrations together with a successful reload in the account router.
- Dispatch is synchronous and serialized per handle. Async callers can use a blocking worker. Each invocation gets fresh Wasm memory. KV, settings, and pending timers are separate for each handle. `set_settings(BTreeMap<String, String>)` replaces the settings visible to that plugin.
- `next_deadline_ms()` reports the earliest Unix epoch deadline. At or after that time, call `dispatch_next_timer(now_ms)` for at most one callback. It returns `None` when nothing is due, or `Some(actions)` including a possibly empty list. Ties resolve by timer key. A failed callback retains its timer for a later retry.
- `checkpoint()` and `restore(checkpoint)` round-trip bounded, serde-serializable per-ID KV, settings, and timers. The embedding host owns persistence and timer wakeups. A successful reload retains state and drops pending timers if the new manifest relinquishes `timers`.

## Guest capabilities

| Manifest capability | SDK operation |
| --- | --- |
| `reply`, `edit`, `send`, `delete` | `host::emit(&Action::Reply(...))` and the corresponding variants |
| `kv` | `host::kv_get`, `kv_put`, `kv_delete` with UTF-8 string keys and values |
| `settings` | `host::setting_get` with a UTF-8 key |
| `timers` | `host::timer_set(key, delay_ms)`, `timer_cancel(key)`. Scheduling replaces the previous timer with the same key. Its callback receives `Trigger::Timer(key)` and a `kind = "timer"` event carrying the scheduling message's identity and topic. |
| `raw-event` | `event.raw_json` contains serialized JSON when the source event has raw data |

Guest writes, cancellations, schedules, and action emission commit together on a successful return. A trap, exhausted fuel, or guest error discards the entire invocation. Host imports are available only during dispatch. The linker exposes the host imports defined by `pagermaid:plugin@1.0.0`.

Each identity check or dispatch receives 4,000,000 fuel units, a 256 KiB Wasm call stack, one linear memory of at most 16 MiB, at most eight core instances, and at most four tables of up to 4,096 elements each. An input event accepts up to 64 KiB of message text and 256 KiB of raw JSON. One callback can make 64 host calls and emit 16 actions of up to 16 KiB of text each. A KV or settings map allows 64 entries and 128 KiB total, with keys up to 128 bytes and values up to 16 KiB. A plugin may keep 64 pending timers with delays from one millisecond to 366 days.

## Verifying the runtime

`cargo test -p pagermaid-wasm` executes two Rust-built components. Ping tests prefer a local build at `examples/ping/plugin.wasm` and fall back to the checked-in `tests/fixtures/ping.wasm` when starting from source. Refresh that fixture from the example's packed output after changing its guest behavior or ABI. The ping tests exercise package loading, action context, capability enforcement, and reload. The services fixture also exercises settings, KV, timer callbacks, rollback, fuel exhaustion, and memory limits.

To rebuild the services fixture, run these commands from the repository root after installing the `wasm32-unknown-unknown` target. The ping build commands are in the [ping README](../../examples/ping/README.md).

```sh
cargo build --manifest-path crates/wasm/tests/fixtures/services/Cargo.toml --release --target wasm32-unknown-unknown --target-dir target
cargo run -p pagermaid-plugin-sdk --features pack --bin pagermaid-plugin-pack -- target/wasm32-unknown-unknown/release/pagermaid_services_test_guest.wasm crates/wasm/tests/fixtures/services/plugin.wasm
```
