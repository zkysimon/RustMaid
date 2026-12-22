# Legacy worker compatibility audit

Run from a local Git checkout containing commit `12727dc2ca29`, with a built `pagermaid-legacy-host` and its CPython environment. Activate the worker's virtual environment or set `VIRTUAL_ENV` to its absolute path. Both measurements use the host's normal `--root` plugin discovery in a fresh, offline instance. The default surface audit reads its checked-in baselines.

```sh
cargo run --offline -p pagermaid-compat-audit -- \
  --legacy-host /path/to/pagermaid-legacy-host --report compat-report.json
```

When running elsewhere, pass `--reference-repo /path/to/local/pagermaid-checkout`. Git must be on PATH and that checkout must already contain the pinned commit and blob. A missing object or failed Git command produces a tool error. The tool disables Git transport and lazy fetching.

The host defaults to the executable beside the audit binary. On Windows use the worker's `.exe` path. Omit `--report` to stream JSON to stdout. The per-dialect counts go to stderr. `--timeout-seconds` defaults to 120. With cached build dependencies the command above also builds offline.

| Exit | Report status | Meaning |
| --- | --- | --- |
| 0 | `match` | All measured reference rows and local role checks matched. |
| 1 | `mismatch` | A target was missing, changed, raised an error, or failed a role or identity check. |
| 2 | `tool_error` | The measurement could not complete. Examples include a missing SDK, a worker failure or timeout, a malformed protocol frame, and incomplete observations. An unwritable report also exits 2. |

### Raw API surface

| Per dialect | Catalog imports | Declared modules | Declared symbols | SDK modules | SDK symbols |
| --- | ---: | ---: | ---: | ---: | ---: |
| Pyro | 156 | 88 | 525 | 3 | 1,110 |
| Modify | 155 | 83 | 427 | 4 | 232 |

The catalogs include 12 Pyro and 17 Modify exports whose shapes come from the historical restorations. Their names are recorded under `reference.catalog_restored_targets`. SDK inventories include the plugin's actual bot instance. Groups can overlap and have independent denominators.

Two generated fixtures share a private temporary instance and one embedded interpreter. Each uses its plugin-scoped imports. Catalog rows execute the original form of `import` or `from … import …`. Surface lookups compare scoped `import_module` and `__import__`. Inspection runs on the worker event loop after discovery so temporary SDK registration hooks have been restored. The fixture reads raw class descriptors and the known handler callback accessor. It records parameter names, kinds, defaults, descriptor kind and sync, coroutine or generator execution according to the reference schema.

The audit compares direct SDK object identities, pinned SDK versions, listener and bound subcommand signatures, and one inert listener registration per dialect from the actual ready frame. Local role checks exercise the two version flags, permission names, the native client and its root alias, shared services and dispatch context, and a scratch SQLite write read from the peer plugin. The client and service checks do not exercise Telegram or HTTP operations.

`dialects.<dialect>.groups.<group>.differences` maps old lookup paths to expected and observed values or an error. Changed shape objects list their differing fields. These commands select one declared symbol and all failed Pyro roles.

```sh
jq '.dialects.modify.groups.declared_symbols.differences["pagermaid.modules.account:bio"]' compat-report.json
jq '.dialects.pyro.groups.roles.differences' compat-report.json
```

`resolved` includes objects found but not inspectable. `matched` requires the group's actual comparison to succeed. Module rows in the frozen surface record import success only. The report includes each observed module name. Shape equality is strict, including implementation types, additive signature changes, and environment-dependent defaults. The recorded Python and SDK versions help interpret differences. The surface report excludes callback execution, transport behavior, candidate-only additions and the application dispatcher. Use the declaration audit below for individual archived listener call sites.

### Archived declaration bindings

Pass `--archives` to produce a standalone declaration report with its own exit status. Use a separate output filename for the raw surface run.

```sh
cargo run --locked --offline -p pagermaid-compat-audit -- \
  --legacy-host /path/to/pagermaid-legacy-host \
  --archives /path/to/local/catalog-zips --report declarations.json
```

The directory must contain all four original ZIPs under the filenames in the pin manifest. The worker checks their complete byte lengths and SHA-256 digests before parsing any source. It scans the verified bytes in memory. Each archive also has a SHA-256 for its ordered declaration rows, derived with the original `check.inventory` and `decorator_audit.method`. This checks the paths, lines, origins, spellings, forms, arities and keyword names independently of the totals. [Archive pins](fixtures/declaration-archives.json)

| Dialect | Decorator expressions scanned | Listener | Raw listener | Subcommand | Declaration sites |
| --- | ---: | ---: | ---: | ---: | ---: |
| Pyro | 277 | 172 | 1 | 13 | 186 |
| Modify | 423 | 320 | 0 | 15 | 335 |

The recorded Linux run on CPython 3.10.22 bound 186/186 Pyro and 335/335 Modify declarations with zero failures. All 335 Modify sites bound to each native builder. The compressed report includes all sites and the worker and auditor binary fingerprints. [Linux declaration report](../../rust-tests/observed/linux-declaration-bindings.json.gz)

The scanner uses the AST collector from the pinned local Git commit to resolve imports, aliases, named decorator factories and subcommand receivers. Only the two locally authored fixture plugins enter `plugins/`. Each registers an inert parent through its scoped listener. The Rust driver verifies that parent's registration in the actual worker ready frame.

For every site, the fixture calls `inspect.signature(...).bind` on the actual worker export with placeholder arguments. Subcommands must bind both to the returned parent's bound `sub_command` method and to the listener with the implicit `__parent_command` keyword. Every Modify site must also bind to the installed Telethon `NewMessage` and `MessageEdited` signatures, including sites declaring `ignore_edited`. The forwarded names come from subtracting the historical framework-only options read as data from the pinned Modify listener. The worker checks the SDK versions, Telethon layer 233, native builder identities and the source digests of both builders and their shared base module.

`total`, `bound` and `changed` count individual declarations per dialect. A previously accepted site counts as changed if any required binding fails. `failures` provides archive, path, line, method and the failing stage. The report retains successful rows, measured signatures, per-stage counts and archive receipts. An unavailable method fails the affected sites. A missing or altered ZIP, wrong SDK build, or incomplete inventory exits 2. This measurement covers argument binding. Published argument expressions, plugin bodies, effective option values and callback dispatch are outside its scope.

```sh
jq '.dialects | map_values({total, bound, changed, failures})' declarations.json
```

### Fixture boundary

The binary embeds the two JSON catalogs and compressed v1.5.14 surface. For the default surface measurement, `git cat-file --batch` reads `12727dc2ca29df4e5285cf7760dfc30bf6e02c86:tests/compat/legacy_api.py` from local Git objects. The driver verifies the Git blob ID `1a7b771a38b28558ddf5815986e72a9d7938c606` and the 15,755-byte payload before staging the reference oracle. Building the Rust package requires no historical Python test files. The Python under `fixtures/` and the copied oracle are developer fixtures excluded from product glue. The JSON report identifies these sources. The default audit reads no plugin archives. In declaration mode archive members are AST inputs only and the ZIP directory is kept off the import path. The worker receives fresh configuration and home directories, an explicit dialect map and only the two generated entries in `plugins/`.

The child inherits runtime library and virtual-environment settings. Its `PYTHONPATH` contains only the temporary probe helpers. A Python startup audit hook blocks external socket operations and session-file access, permits local interpreter socketpair and IPv6 checks, and blocks subprocess launches during the probes. Use a trusted worker and dependency environment. The driver closes stdin for normal shutdown, checks the exit status and single ready frame, and verifies the worker PID and complete per-target evidence before scoring.
