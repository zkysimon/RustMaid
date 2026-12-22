# Offline replay benchmark

This developer tool launches an existing `rustmaid` executable with `--root <temporary-directory> replay - --responses <local-script>`. Use the current release app, its matching worker, the packaged ping directory and the local pinned Pyro archive. The driver extracts only the reviewed Pyro member and verifies both Python sources and the Modify license before installation. Linux uses `unzip`. Windows uses the system `tar.exe`. The program, staging logic and measurements are Rust. The Python SDKs run only in mixed-mode child processes. [Source pins](../fixtures/sources.json)

Run from the repository root with the app and worker in `BIN`. Pass a directory containing `plugin.toml` and `plugin.wasm` to `--ping`. Use the example from a current core release or a local build. On a clean checkout, you can also copy `crates/wasm/tests/fixtures/ping.wasm` to `examples/ping/plugin.wasm` to run the commands below. [Build the example](../../examples/ping/README.md)

```sh
BIN=${PAGERMAID_TEST_BIN:-${CARGO_TARGET_DIR:-target}/release}
ARCHIVES=${PAGERMAID_TEST_CATALOG_DIR:-./snapshots}
cargo run --locked --release --manifest-path rust-tests/bench/Cargo.toml -- \
  --app "$BIN/rustmaid" --worker "$BIN/pagermaid-legacy-host" \
  --ping examples/ping --archives "$ARCHIVES" \
  --warmup 25 --samples 200 --trials 3 --deadline-seconds 180 \
  --build-label "Cargo release, supply your compiler and SDK versions" \
  --report replay-benchmark.json
```

On Windows, pass paths to the two `.exe` files. Use a new report filename each time. Set `VIRTUAL_ENV` to the worker's fixed SDK environment, or set `PYO3_PYTHON` to that environment's interpreter. For a relocated CPython installation, the driver also passes through `PYTHONHOME` and runtime library paths. For an OS-enforced network boundary on Linux, run the compiled driver under `unshare --user --map-root-user --net`. The report records hardware, executable and component fingerprints, complete trial samples, order statistics and child-process memory.

For a current Windows release build, select the worker's SDK environment and use the native MSVC toolchain.

```powershell
$bin = if ($env:PAGERMAID_TEST_BIN) { $env:PAGERMAID_TEST_BIN } elseif ($env:CARGO_TARGET_DIR) { Join-Path $env:CARGO_TARGET_DIR release } else { 'target/release' }
$archives = if ($env:PAGERMAID_TEST_CATALOG_DIR) { $env:PAGERMAID_TEST_CATALOG_DIR } else { "./snapshots" }
cargo +stable-x86_64-pc-windows-msvc run --locked --release --manifest-path rust-tests/bench/Cargo.toml -- --app "$bin/rustmaid.exe" --worker "$bin/pagermaid-legacy-host.exe" --ping examples/ping --archives "$archives" --warmup 25 --samples 200 --trials 3 --deadline-seconds 180 --build-label "Windows Cargo release, supply your compiler and SDK versions" --report replay-benchmark-windows.json
```

The frozen release measurements reference `build/PagerMaid-Rust/<platform>/bin` and the `pagermaid` executable. Their fourth replay event used an explicit dialect qualifier. To reproduce those runs, pair the recorded binaries with the archived driver and fixtures. [Historical measurements](../replay-performance.md) · [Archived driver and fixtures](https://github.com/zkysimon/RustMaid/tree/f8170be29f6d8097ddd4b42f42ed9d3c107ecc83/rust-tests)

## Measurement

Each registry and mode has its own temporary instance. Each trial starts a fresh CLI against that instance after the registration preflight. It sends the four fixture events together before warm-up and again after timing. Both controls verify every expected stdout frame, including the silent incoming hyperlink and the following `,ping` forum reply. It then closes stdin, checks for additional output and requires a successful exit. A mismatch, missing child or deadline fails the run. The report identifies an interrupted measured trial and preserves completed trials. [Fixtures](../fixtures)

Each warm-up and timed cycle uses the exact reply-producing inputs. Native-only sends `,ping`. Mixed mode sends Pyro `,get_status`, Modify `-hl` and native `,ping` in that order. Both modes require the installed component's `pong` reply in the triggering topic. The input IDs, text, entities, RPC results and complete expected actions are fixed across repetitions. The driver starts a monotonic timer immediately before writing one update and stops after reading the last expected action line. It then compares every JSON field. The child may still be consuming its final local RPC response at that point. Silent controls have no individual timing. One update is in flight at the stdin/stdout boundary.

Trials alternate native-first and mixed-first within each registration setting. P50 and p95 use nearest rank over all samples for each scenario and command. The mixed aggregate weights its three commands equally. Memory checkpoints are outside timing, after warm-up and after the closing control with stdin open. Each snapshot records the main PID and verifies the direct SDK worker PID in mixed mode. Linux also records the lifetime RSS high-water mark (VmHWM) and Windows records PeakWorkingSetSize. The CLI preloads its expected RPC script, and the report gives the script size for each workload.

For the loaded registry, the driver adds 125 dormant command names to a temporary ping manifest and another 125 to the project's native services test component. It clears the latter's subscriptions and capabilities. The components' compiled bytes stay intact. The CLI registers each spelling for new and edited messages. The driver compares all 500 unrelated rows against the actual `plugins` registry before timing. The baseline layout uses the original ping package. [First-party services fixture](../../crates/wasm/tests/fixtures/services)
