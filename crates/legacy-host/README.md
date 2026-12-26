# Legacy worker

Build `cargo build -p pagermaid-legacy-host` with CPython development headers/import library available to PyO3. The worker is a separate executable. The main application can run without CPython. Install the pinned SDKs and facade services with `python -m pip install -r crates/legacy-host/requirements.txt` and add the dependencies of the plugins you enable. The two TeamPGM SDK distributions use TL layer 233.

The operating system must be able to load the selected CPython shared library at startup. On Windows, put the directory containing `python3XY.dll` on `PATH`. On Linux, install `libpython` in the loader's search path. For standalone CPython distributions, `PYTHONHOME` can identify the matching base installation. `PYO3_PYTHON` selects the build interpreter. For a virtual environment, set `VIRTUAL_ENV` to its directory when starting the executable. The worker adds that environment's site-packages, including .pth files.

## Wire protocol

Launch `pagermaid-legacy-host --root <instance-path>` with pipes for stdin and stdout. All frames are UTF-8 JSON objects terminated by LF. Plugin output, including file descriptor 1 and inherited child process stdout, goes to stderr. Plugin reads of process stdin see EOF. Drain stderr separately.

| Direction | Frame |
| --- | --- |
| Worker → parent on successful discovery | `{"type":"ready","registrations":[{"plugin":"example","handler":"0","dialect":"pyro","command":"ping","kind":"message","sudo":false}]}` |
| Parent → worker | `{"type":"dispatch","id":12,"plugin":"example","handler":"0","event":{"id":7,"chat_id":-123,"sender_id":42,"text":",ping","outgoing":true,"kind":"message"}}` |
| Parent → worker event-loop probe | `{"type":"ping","id":13}` returns `{"type":"result","id":13,"actions":[],"stop":false}` from the asyncio loop |
| Parent → worker before routing each update | `{"type":"observe","id":11,"event":{"id":7,"chat_id":-123,"text":"answer","kind":"message"}}` |
| Worker → parent after dispatch or observation | `{"type":"result","id":12,"actions":[],"stop":false}` or `{"type":"error","id":12,"error":"..."}` |
| Worker → parent during SDK calls | `{"type":"rpc","id":1,"action":{"op":"raw","chat_id":0,"text":"","extra":{"tl":"...","dc_id":2}}}` |
| Parent → worker | `{"type":"rpc_result","id":1,"value":{"tl":"..."}}` or `{"type":"rpc_result","id":1,"error":{"code":400,"message":"MESSAGE_ID_INVALID","method":"messages.editMessage"}}` |

`observe` and `dispatch` accept an optional unsigned 64-bit `packet_id`. Give all frames for one incoming update the same packet ID and allocate a fresh one for the next update, even when the update bytes repeat. The worker caches SDK views for up to `health.worker_concurrency` packets. When observation has already completed for a queued update, the parent sets `observed: true` on its dispatches to avoid notifying a later waiter after cache eviction. Older callers use a separate contents-hash key space.

A generation advertising `cancel_callback_v1` accepts `{"type":"cancel_callback","id":12}` for a submitted callback. A cancellation uses the original request ID and produces no separate acknowledgment. The parent holds the slot until the original terminal response and retires an unresponsive worker if the cancellation grace period expires. RPCs may include a top-level `callback_id` so queued operations can be cancelled before they run. A cancellation cannot undo an operation that has already started.

The parent sends `reload_pre` and `reload_retire` lifecycle frames to the old generation before importing replacements. After cleanup it opens a staged generation and sends `reloaded` to run load-success hooks. The first batch install uses `startup` to run startup hooks as well. Staged imports that are discarded never run activation hooks.

The parent sends `evaluate` with the matched Python code, packet ID and original event after authorizing an owner command in Saved Messages. The reply contains the text field `evaluation`. Ordinary dispatch requests only select registered callbacks.

For command dispatch, optional top-level `matched_prefix` and `matched_command` strings carry the router's matched spellings, including aliases. Supply both together. The facade uses them for the SDK match object and plugin arguments. For calls without match metadata, it recognizes the longest configured owner prefix or the sudo prefix `/`.

The parent observes each update so conversations can receive replies even when there is no matching handler. On SDK filter misses and explicit continuation, results also carry `"propagation":"skipped"` or `"propagation":"continue"`. A normal callback returns `stop:false` and a stop-propagation exception returns `stop:true`. A dispatch for an unknown registration returns a correlated error. Each frame can occupy at most 16 MiB including its terminating LF.

The two directions allocate independent unsigned 64-bit request IDs. Service RPCs while waiting for dispatch. Multiple handlers and calls may be outstanding at once and may finish in any order. The parent runs up to 16 SDK RPCs and separately reserves four slots for framework operations. Additional requests wait within the RPC deadline. The parent limits pending RPCs to 512 and their combined input to 32 MiB. The worker also limits outstanding calls per generation to 512. The reply must echo the corresponding ID. Use exactly one of `value` and `error`. A Telegram RPC code and wire message produce the native SDK exception for the original request. The worker also accepts the Rust backend's normalized `name` and numeric `value` fields or its formatted RPC error string. Other error strings become Python RuntimeError exceptions. `extra.tl` is standard base64 of a serialized boxed request, and `value.tl` contains the serialized response bytes. The response uses the request's result type (including vectors). Absent `dc_id` selects the primary DC. Completed RPCs have already taken effect and do not appear in `result.actions`. Never automatically replay unacknowledged sends after a disconnect.

The optional `event.raw` object accepts `tl` (one boxed update), `users` and `chats` (arrays of boxed entities), all standard base64. `self_id` and `dc_id` can supply account metadata. For message and edited-message fixtures without wire data the worker constructs native update and entity objects from marked peer IDs, direction, text, and optional topic ID. A raw-only update requires wire data. A bounded cache retains previously delivered peer metadata for subsequent sparse updates. Both managed clients use in-memory sessions. A plugin can explicitly read or export local SQLite files with `pagermaid.utils.SessionConvert`. The conversion runs offline and leaves the managed account connected as before.

Plugin discovery loads enabled Python files and packages from the instance's `plugins/` directory. Renaming `foo.py` to `foo.py.disabled` disables it at the next discovery. The optional `data/plugin_dialects.json` maps plugin IDs to `pyro` or `modify`. The facade receives one shared managed client of each SDK type through `bridge.pyro` and `bridge.modify`. The ready frame contains the installed routes. If individual plugins fail discovery, it also includes an `issues` array, for example `[{"family":"legacy","plugin":"broken","error":"RuntimeError: import failed"}]`. Registrations from failed imports are rolled back. A failure in global discovery or configuration exits the worker before it emits `ready`. Startup and load hooks run on the managed loop and can immediately call the parent. Dispatch waits for startup to finish. On EOF the worker cancels outstanding handlers and RPC futures, runs shutdown hooks and closes the SDK's in-memory storage. Startup failure exits nonzero with diagnostics on stderr. A supervisor should apply its own deadline to callbacks and kill/restart an unresponsive process.

The SDKs serialize ordinary sends, edits, media chunks and raw calls through the same RPC endpoint. Secondary DC requests carry `dc_id`. CDN redirects requiring a separate CDN session raise `NotImplementedError`. Callback-created asyncio tasks inherit forum context for sends to the originating topic.

## Account lifecycle

Explicit SDK lifecycle calls use ordinary RPC frames with `op` equal to `account.status`, `account.connect`, `account.start`, `account.disconnect` or `account.logout`, and an empty `extra` object. Return a status object such as `{"state":"paused","authorized":true,"connected":false,"self_id":42}`. The first three fields are required. The `initialized` flag reports whether the update loop is running. Pyrogram `initialize()` requests `account.start` for a connected client and returns `None` when the parent confirms `connected`, `authorized` and `initialized` are all true. Other operations accept replies that omit `initialized`. Both SDK views change on acknowledgement. Pyrogram stop pauses the parent connection. Start returns the calling client, Pyrogram connect returns the authorization flag, and Telethon connect and disconnect return None. Telethon logout returns False for a Telegram RPC rejection. Other transport failures reach the caller as exceptions. Logout success clears the SDK identity and peer caches.

Entering a context borrows the running account or requests a start if needed. Exiting a borrowed context releases the scope. Ordinary discovery and dispatch use the already-managed account. Explicit status checks reach the parent, and synchronous callers run lifecycle transactions on the worker's owner loop.

### Optional owner-specific retirement

Workers advertising `"plugin_unload_v1":true` support a parent-only two-phase
control operation: `{"type":"plugin_unload","id":21,"owner":"example","commit":false}`
checks eligibility without mutation; `"commit":true` requires the matching plan,
an unchanged registration snapshot and the owner's staged removal from disk.
Both return a regular correlated result frame with `"unload":true` or
`"unload":false`, empty actions, and no propagation override. A false result
means no owner was retired. A lost or invalid commit receipt is not retryable
against the same worker; the app must restore its authoritative disk state and
replace that worker. Older workers omit the capability and retain the normal
generation-replacement path.

The worker declines an unload while the target has an active dispatch, a
global lifecycle is pending, or additive registration publication is
unresolved. Ordinary observations of updates are not blocked: an eligible
passive owner cannot have conversation waiters. Other owners' ordinary callbacks are not cancelled. Retired handler
IDs become inert tombstones for packets that retained old routing snapshots;
they can never invoke a replacement callback. Only the normal package
transaction can authorize the new route snapshot. This is not a Python
sandbox, an arbitrary-module reloader or a relaxation of catalog validation.

### Optional owner-specific reconciliation

A worker advertising `"plugin_reconcile_v1":true` additionally accepts
`{"type":"plugin_reconcile","id":30,"owner":"example"}` after the parent has
staged an authorized plugin file mutation or selected an existing file for
reload. Preparation does not alter the live registrations. The correlated
receipt contains either `"reconcile":{"phase":"unsupported"}` or
`"reconcile":{"phase":"planned","token":30,"snapshot":{"registrations":[],"issues":[]}}`
(the snapshot contains the proposed full registration table). A syntax or
other definite validation error is a correlated error, rather than silently
falling back to unrelated lifecycle hooks.

After validating that table, the parent commits with
`{"type":"plugin_reconcile","id":31,"owner":"example","token":30}`.
The correlated receipt contains `"reconcile":{"phase":"committed","applied":true}`
or `"applied":false`. The latter leaves the predecessor intact. Only the
exact, still-current prepared candidate may commit, and all replaced handler
IDs are retired. Any intervening additive registration publication, global
lifecycle operation, or other owner mutation invalidates the plan. The parent
must serialize plans and commits behind its normal mutation lock; a lost
commit receipt closes the uncertain worker. Older workers or unsupported
plugin shapes still use the ordinary generation replacement path.

### Optional whole-table reconciliation

A worker advertising `"plugin_reconcile_all_v1":true` supports the parent-only
`{"type":"plugin_reconcile_all","id":40}` plan request with the same
`unsupported` or `planned` receipt shape as owner-specific reconciliation.
A plan's complete table must contain new callback IDs for every active plugin.
The parent validates it and commits only using
`{"type":"plugin_reconcile_all","id":41,"token":40}`. The one-shot token is
bound to this worker and this full-table scope; a single-owner token cannot
commit a global plan or vice versa. An admitted old callback, lifecycle
transition, additive publication, or another mutation invalidates the plan.

The worker accepts only idle callback/lifecycle state and the facade's
conservative lifetime-passive set; unsupported global replacements use the
existing generation-replacement path. All old route IDs become inert on
success. A declined commit makes no live change; a lost/malformed commit
receipt retires the worker. No global reload capability is exposed to
Python plugins or worker-to-parent RPCs.

### Resident interpreter

The app requests the resident protocol with `PAGERMAID_LEGACY_GENERATIONS=1`.
The supervisor's initial `ready` then advertises `generation_host_v1` and an
empty table. A parent-only `open_generation` frame carries a request `id`, a
fresh numeric `target` and a boolean `staged`. Its correlated result wraps the
ordinary worker handshake in `generation_ready`. The parent validates that
table before publication. A staging error is a correlated error.

For that logical worker, dispatch, observation, lifecycle, reconciliation,
RPC and their replies carry `generation: target`. Request IDs and RPC IDs
each have a process-wide sequence. Every generation has its own SDK clients,
asyncio loop and parent RPC endpoint. The parent keeps an old generation
available to already admitted packets. A parent-only `close_generation`
request names its `target` and receives an empty result once shutdown finishes.
EOF closes all generations. An unexpected `generation_exited` frame or a
transport failure triggers the supervisor's ordinary recovery. The protocol
uses the existing private pipes on both Linux and Windows.

Direct invocations without negotiation use the original single-generation
protocol. Set `PAGERMAID_LEGACY_GENERATIONS=0` on the app to use it with
plugins that need Python's main thread.

## Plugin loading

A Pyro or Modify plugin can import `load_all` and `reload_all` from `pagermaid.common.reload`. Both are zero-argument coroutines returning `None`.

- `await load_all()` uses the current plugin list and the worker's module cache. Newly listed enabled entrypoints publish their actual registrations to the parent over the existing RPC connection. The `pagermaid.registrations` operation carries the full `registrations` and `issues` arrays. The parent validates that additions belong to the current worker and preserves in-flight packets' routing tables. The loader refreshes the local plugin catalog, then awaits load-success and startup hooks in that order. Repeated calls keep existing modules and callbacks. Adding a file on disk alone does not select it for this pass.
- `await reload_all()` from an authorized callback performs a hot reload. The current worker runs reload-pre hooks before the replacement imports plugin code. The replacement runs load-success hooks. The original packet finishes on its own registrations, and subsequent updates use the newly published handlers.
- A lifecycle call nested inside a running lifecycle hook, including a child task awaited by that hook, returns immediately. Independent calls to `load_all()` are serialized on the worker loop.

The integration test uses both actual import paths and SDK callbacks. Run it with the matching app, legacy worker and pinned Python environment using `cargo test -p rustmaid --test legacy_load_all -- --ignored --nocapture`. [Lifecycle regression](../app/tests/legacy_load_all.rs)

## Framework calls

`await bridge.wire.framework("query", method, params)` sends `op:"pagermaid.query"`. Queries can run in startup hooks. The command form sends `op:"pagermaid.command"` and requires a live dispatch with a parent-issued packet ID. Both carry `extra:{"method":"...","params":{...}}`, with `packet_id` added by the worker when the active scope supplies it. The parent authorizes commands against the original packet and validates the method allowlist. A command from a detached task after its handler completes raises PermissionError.

The Rust modules own IPC, correlation, native event construction, TL codecs and peer caching. [compat/python/sdk.py](../../compat/python/sdk.py) contains the coroutine adapters for the pinned SDKs and the managed asyncio loop.

Run the SDK integration test in an environment containing the optional dependencies with `cargo test -p pagermaid-legacy-host --test worker -- --ignored`. It exercises interleaved RPCs, structured errors, native raw update decoding, an incoming conversation reply, plugin stdout and stdin isolation, and cancellation on EOF.

A plugin can read the value set by `apt setting NAME KEY VALUE` with `from pagermaid.services import get_plugin_setting`. Calling `get_plugin_setting("KEY")` reads its own current value and returns `None` when unset. The loader supplies the package name.
