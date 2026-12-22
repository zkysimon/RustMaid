# Catalog acceptance for the merged runtime

This document records the Python/C++ baseline at `12727dc2ca29`. Run the historical commands below from that revision. For the Rust application use the [mixed-plugin replay](../../../docs/rust-compatibility.md) and [Rust compatibility auditor](../../../crates/compat-audit/README.md).

Run the historical audit with the same Python environment that runs that revision of PagerMaid. It requires both pinned SDKs, the compiled native extension for that interpreter, and the four local ZIP files named below. Run the command from the source root.

```sh
python tests/unified/catalog_check.py --archives ../snapshots --candidate build/PagerMaid --report ../snapshots/merged.json
```

Omit `--candidate` to check the editable source root. Build a release with `python build.py` or build the extension for the source root with `python build.py --native-only`. The audit returns a nonzero exit status for missing targets, incompatible bindings, failed callbacks or unexpected external I/O.

| Catalog | Archive filename |
| --- | --- |
| Pyro default | `pyro-cc82a684c63381abfa87738621e9515865f3c64a.zip` |
| Pyro historical asset | `legacy-asset-pyro-c1655b32a6220300bfe17e577b3c968853645ff0.zip` |
| Modify default | `modify-75d9a59ef24e2b51baf121bcc8211e62ae567cd2.zip` |
| Modify historical asset | `legacy-asset-modify-c3ac15017f70067d464bebe46ada87a44e088811.zip` |

The inventory checks the reference index and every Python source digest before parsing the archives. All 366 Python files contribute to the AST inventory. The 356 plugin and helper files contribute 2,135 explicit in-scope import occurrences, including historical revisions and type-checking imports. Each distinct target counts once per ecosystem. [Archive provenance](../../legacy_plugins/README.md)

## What runs

One isolated interpreter loads a fresh copy of the selected application and discovers a single `plugins/` directory. It contains 311 generated modules consisting of an import statement each, plus the reviewed `get_status.py` and `hyperlink.py` copied byte for byte from the pinned sources. The generated modules receive their source catalog through the production installer's per-plugin origin map. The two callbacks keep their original imports and declarations so the loader must infer their dialects. Both ecosystems remain loaded throughout the probe.

The parent compares the objects bound inside the loaded modules. The JSON evidence gives each import's archive paths and lines, dialect, recorded shape and observed shape. Class and native module names, callable argument names, kinds and defaults, async status, instance types and ordinary module identities are checked. Every direct SDK import must also be the identical object exposed by the installed SDK. A disabled Redis value of `None` counts as an imported value. The two SDKs must come from their installed distributions, both public bot aliases must resolve to the right native client, and both plugin families must see the same scheduler, SQLite store, HTTP client, active-message dictionary and lock.

The four archives contain 700 decorator expressions. The AST audit follows named factories, aliases and bound subcommands, then supplies inert positional and keyword placeholders to the measured signatures. The 186 Pyro and 335 Modify listener declarations include 28 subcommands and one raw listener. Modify's forwarded options must also bind against both installed Telethon message-event builders. No published decorator argument expression is evaluated for this check.

## Observed compatibility

The editable source and the Windows release under `build/PagerMaid` passed with CPython 3.13.15, Pyrogram 2.0.155.dev10 and Telethon 1.45.0.

| Ecosystem | Distinct imports | Present on v1.5.14 | Restored | Exact recorded shape | Verified view with a different implementation name | Listener declarations bound |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Pyro | 156 | 144 | 12 | 156 | 0 | 186 |
| Modify | 155 | 138 | 17 | 151 | 4 | 335 |

Both Modify `bot` imports refer to the same `TelegramClient` subclass. It retains the native call signature and sends via the primary Pyrogram client. The Modify `self_prune` object is an instance of the plugin's `CommandHandler` subclass. The probe exercises the exact `.handler(message)` call used by `dme/main.py` with an invalid count and checks the input-error edit. The Modify `version` module has a dialect-specific module name and the original four version and SDK flag values. The report preserves both the actual origin and the basis for accepting each of these four views.

Two decoded updates go through the compiled router and one production dispatcher worker. Only the primary RPC boundary supplies local Telegram replies. Pyro `,get_status` must edit the message with custom emoji ID 17 and its expiration. Modify `-hl` must make both edits and emit a text-URL entity with previews disabled. The probe checks the native event and its client at each request, the shared dispatch claim, and the exact packet and edit counts. It uses an in-memory peer database, dummy API settings and no account session file.

## Reference evidence

The two JSON fixtures retain the shapes measured on the corresponding v1.5.14 original. Each fixture lists the targets absent from that original separately. Only those 12 Pyro and 17 Modify shapes come from the earlier verified restorations. The fixtures also identify each original commit, source fingerprint, native dependency version and listener signatures. The restoration fingerprint identifies the earlier audited candidate used for the missing symbols. The running Python version determines the standard-library enum metaclass name and invocation signature.

To remeasure either original control, append `--reference-pyro /path/to/PagerMaid-Pyro` or `--reference-modify /path/to/PagerMaid-Modify`. The checker verifies the original's source fingerprint and runs its existing isolated control, including its digest-checked game sample and the historical Modify hyperlink sample. The merged candidate still runs once with both SDKs. No former candidate build directory or previous audit report is an input.

The runtime coverage is limited to the imported framework, SDK and HTTPX APIs, the statically bound declarations, and the two reviewed callbacks. Plugin-specific third-party libraries and the other published plugin bodies are outside this acceptance test.
