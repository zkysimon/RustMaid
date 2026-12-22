# Unified Python API check

The checked-in baseline data is consumed by the [Rust compatibility auditor](../../crates/compat-audit/README.md). The measures and commands below describe revision `12727dc2ca29`. Run them from a checkout of that revision with its combined Python environment and C++17 extension built. The default candidate is the workspace root. A standalone unified release can be passed with `--candidate`.

```sh
python tests/unified/surface_check.py --report surface.json
python tests/unified/surface_check.py --pyro-reference /path/to/PagerMaid-Pyro --modify-reference /path/to/PagerMaid-Modify --write-baseline reference.json --report surface.json
python tests/unified/surface_check.py --baseline reference.json --report surface.json
python tests/unified/surface_cases.py
```

The default run uses the checked-in `surface_v1514.json.gz` reference measurements and the unified application. The baseline was measured on Windows with CPython 3.13.15 and the pinned SDKs. The worker reports host or SDK version differences and compares their actual defaults. The optional reference flags regenerate measurements with the current interpreter by verifying the upstream Python trees and measuring them in isolation. Both reference paths can be omitted when regenerating with `--write-baseline` on the development machine, where they default to the cached upstream clones. Each run stages one unified candidate.

Each candidate run stages the application and only two locally authored fixture plugins. The normal loader assigns their dialects. Both plugins resolve the original module names through their own bound imports in one worker. The check verifies the native extension, one Pyrogram owner, a Telethon view of that owner, and shared SQLite, scheduler, and dispatch context. The JSON records each public module lookup and the resulting module’s actual name. Its summary separates exact callable shapes, additive changes, and other differences. Independent role checks exercise a cross-scope SQLite write and read, permission naming, and SDK selection through the public version module. The transport section records the actual method provider even when the facade and original expose identical signatures.

The declared inventory covers 525 Pyro and 427 Modify names, including class constructors, descriptors, package reexports, and decorated handlers. A separate inventory checks the callable API on the actual bot, the native SDK client and message classes, Pyro chat and user classes, and Modify new/edited-message event types. Properties are inspected without running their getters. Additional candidate APIs are permitted.

For a changed signature the checker tests the original positional arities and keyword binding constraints, including variadic inputs. A rejected call includes a concrete argument pattern. Changes to defaults, argument destinations, descriptors, async behavior, and callback targets are reported independently. A wrapper accepting arbitrary arguments does not establish what it does with those arguments. The report also records known primary-owned account operations and intentionally inactive telemetry helpers without invoking them.

### Managed Telethon lifecycle

The managed bot uses the primary Pyrogram account for every Telegram RPC. `start` connects that primary if necessary, discovers its authorized user, and starts its update workers. A synchronous caller receives the bot. A caller on a running event loop awaits it. Both `async with bot` and `with bot` borrow this singleton. Exiting a scope, including a nested scope or an exception, leaves the primary and the other plugins running.

An explicit `disconnect()` has the same dual-mode calling convention as `start()` and stops the primary while preserving plugin registrations for a restart. Explicit disconnect and logout pause the console/Web connection monitor and drain its in-flight SDK work. If a previous SDK recovery still owns the connection, the management call raises a connection error. A rejected logout restores supervision. An accepted stop keeps the application and Web login available. A later authorized managed start or application login re-arms the monitor.

A direct `connect()` opens the primary transport. Call `start()` to initialize its update workers after a direct login. On an unsigned-in primary, the native code, bot token and two-step password flows commit the user returned by Telegram. QR login requires updates and a single active wait on the same connection. The login notification triggers a server confirmation request. A login DC migration stops the old primary endpoint before Pyrogram opens the replacement. An authorized primary keeps its existing account. Telethon 1.45.0 itself rejects third-party account creation in `sign_up`.

An explicit `log_out` returns true after Telegram accepts `auth.logOut`. Outside a worker it also waits for shutdown and deletion of the active primary storage. Inside a worker it schedules that local cleanup so the dispatcher can finish the callback. A caller outside the worker can await `bot.disconnected` for completion. Telegram RPC rejection returns false and retains the local session. Configured session strings and historical session backups are outside the active storage deletion.

`set_proxy` accepts Telethon SOCKS4, SOCKS5 and HTTP tuples or dictionaries, MTProxy triples, and `None`. The primary uses the setting on subsequent connections and reconnects. Its transport dials Telegram DCs by IP and has no per-proxy DNS-resolution switch. Plugins that instantiate their own native `TelegramClient` use that SDK's ordinary independent session and lifecycle.

Exit **0** means the measured call surfaces have no differences beyond additive signatures or accessors. Exit **1** identifies non-additive differences, including intentional ones, or a failed semantic role check. Exit **2** indicates setup failure. The active application runner, real network sessions, and arbitrary third-party plugins are outside this check.
