# Published plugin compatibility

These measurements describe the Python/C++ baseline at `12727dc2ca29`. Run historical commands from a separate checkout of that revision. The Rust release is checked with the [mixed-plugin replay](../../docs/rust-compatibility.md) and the [Rust compatibility auditor](../../crates/compat-audit/README.md).

The audit compares published plugin imports and decorator call shapes with the same backend's v1.5.14 release. It records every Python import site, then resolves the PagerMaid, pyromod, native SDK and legacy HTTPX imports in isolated runtime processes. The JSON report includes the plugin, line, local alias, runtime object kind, native class origin and callable signature. Signature comparison covers argument names, kinds and defaults, and whether the callable is asynchronous. Type annotations, plugin-specific dependencies and arbitrary callback behavior are outside this comparison.

## Source pins

Both v1.5.14 releases copy the **root** `config.gen.yml` on first run. The default remote appears on line 63. In `pagermaid/common/plugin.py`, line 215 selects `Config.GIT_SOURCE`, line 206 fetches `list.json` and line 73 fetches `<name>/main.py`. The hosted indexes matched the corresponding pinned GitHub indexes byte for byte.

| Backend | Reference commit | Native dependency commit | Default catalog and pinned module archive |
| --- | --- | --- | --- |
| Pyro | `35fff9bd735c0bc07f524133e19029cea6821058` | TeamPGM/pyrogram `cdd0860a0db19e9aa14af754a33ed110c5c3f97e` (`2.0.155.dev10`) | [v2 index](https://v2.xtaolabs.com/list.json) · [PagerMaid_Plugins_Pyro@cc82a684c63381abfa87738621e9515865f3c64a](https://codeload.github.com/TeamPGM/PagerMaid_Plugins_Pyro/zip/cc82a684c63381abfa87738621e9515865f3c64a) |
| Modify | `96b7e623bb036e7f193debd30c85d6c8b2a8aaf0` | TeamPGM/Telethon `e0143b4d8750b67da638b1f3a55881477ddeed9d` (`1.45.0`) | [v1 index](https://v1.xtaolabs.com/list.json) · [PagerMaid_Plugins@75d9a59ef24e2b51baf121bcc8211e62ae567cd2](https://codeload.github.com/TeamPGM/PagerMaid_Plugins/zip/75d9a59ef24e2b51baf121bcc8211e62ae567cd2) |

The separate `pagermaid/assets/config.gen.yml` files point to GitLab's `Xtao-Labs/PagerMaid_Plugins`, now `teampgm/PagerMaid_Plugins` (project 34002535). The Pyro template names branch `v2` on line 58. Modify names `master` on line 65. The archive names below correspond to `--asset-archive`. The checker verifies the index SHA-256 and the fingerprint of every Python file in all supplied archives.

| Asset catalog | Pinned source |
| --- | --- |
| Pyro, 2022-06-08 | [c1655b32a6220300bfe17e577b3c968853645ff0](https://gitlab.com/api/v4/projects/34002535/repository/archive.zip?sha=c1655b32a6220300bfe17e577b3c968853645ff0) |
| Modify, 2024-03-15 | [c3ac15017f70067d464bebe46ada87a44e088811](https://gitlab.com/api/v4/projects/34002535/repository/archive.zip?sha=c3ac15017f70067d464bebe46ada87a44e088811) |

## Verified results

Both releases passed `--require-all` on Windows with Python 3.13.15 and on Ubuntu 24.04 with Python 3.10.22. Each environment had only its own pinned Telegram SDK installed. All 311 profile-specific import targets resolved, and every target available on the corresponding reference retained the recorded runtime shape. Each JSON report records the candidate source fingerprint for its run.

All 366 Python files in the four archives parsed. They contained 3,327 name occurrences in explicit import statements. The 356 plugin or helper files contributed 2,135 in-scope occurrences. The other ten files were repository maintenance scripts. The denominator includes conditional and type-checking imports, entries marked `supported: false` and separate historical revisions of a plugin. Within each row, each distinct import target counts once.

| Backend and source group | Files | Reference resolved / checked | Candidate resolved / checked |
| --- | ---: | ---: | ---: |
| Pyro, default catalog | 118 | 138 / 141 | 141 / 141 |
| Pyro, default repository `alpha/` | 3 | 26 / 26 | 26 / 26 |
| Pyro, asset catalog | 15 | 17 / 26 | 26 / 26 |
| Modify, default catalog | 44 | 99 / 99 | 99 / 99 |
| Modify, default repository `old_plugins/` | 71 | 63 / 78 | 78 / 78 |
| Modify, default repository `keyword_func/` | 4 | 2 / 7 | 7 / 7 |
| Modify, asset catalog | 93 | 70 / 87 | 87 / 87 |
| Modify, asset repository `keyword_func/` | 4 | 2 / 7 | 7 / 7 |
| Modify, asset repository unlisted modules | 4 | 5 / 8 | 8 / 8 |

- Both profiles expose the `pagermaid.listener._lock` imported by `dme/main.py:8`. On references and candidates, the runtime probe observed dispatch acquiring this exact lock, releasing it before the callback with the message claimed in `read_context`, and clearing the claim afterward.
- Pyro exposes 156 / 156 distinct targets. These include the 12 missing on v1.5.14, including `pagermaid.logs`, `pagermaid.single_utils.{safe_remove,sqlite}`, `pagermaid.sub_utils.Sub`, `pagermaid.utils.{Message,client,edit_delete,from_self}`, the root `bot` and `scheduler` exports, `pyrogram.raw.types.EmojiStatusUntil` and `pyrogram.types.ChatEventFilter`.
- Modify exposes 155 / 155 distinct targets. The 17 additions include `pagermaid.{bot,log,persistent_vars,redis,redis_status,scheduler,silent,user_id,working_dir}`, `pagermaid.listener.config`, `pagermaid.modules.prune.selfprune` and `pagermaid.utils.{Message,attach_log,clear_emojis,client,obtain_message,upload_attachment}`. The archived `from pagermaid import config` followed by `config["git_source"]` returned the configured URL on the candidate. The reference failed that lookup. The offline probe also distinguishes a valid disabled `redis` export with value `None` from a missing import.
- The historical Modify asset catalog stores all 93 entrypoints as `<name>.py`. The installer now tries `<name>/main.py` first and falls back to the flat file on HTTP 404. An offline installer test uses inert file bodies to verify both layouts, URL-quoted names, preservation of local version metadata, and the legacy `des-short` field on both profiles. [Historical installer test](https://github.com/zkysimon/RustMaid/blob/12727dc2ca29df4e5285cf7760dfc30bf6e02c86/tests/unified/test_plugin_catalog.py#L309)

## Published decorator declarations

The checker inspected 700 decorator expressions. It resolves imported and assigned aliases, named decorator factories, module-qualified exports and subcommands on functions decorated with a resolved listener. It binds inert placeholders for positional and keyword arguments to the public signatures on each staged release. For Modify it also checks forwarded keyword names against the native `NewMessage` and `MessageEdited` signatures. It never evaluates a published argument expression to determine its value.

| Backend | All expressions | `listener` | `raw_listener` | Bound `sub_command` | Distinct call shapes | Framework declarations bound, reference and candidate |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Pyro | 277 | 172 | 1 | 13 | 35 | 186 / 186 |
| Modify | 423 | 320 | 0 | 15 | 31 | 335 / 335 |

All 521 framework declarations bound on both releases. There were zero rejected shapes, zero indeterminate `*args` or `**kwargs` expansions, and zero downstream builder signature mismatches. On the candidates the checker classified the remaining 179 expressions as other decorators. These include a plugin-local `CommandManager.subcommand` and direct SDK and scheduler decorators. On the references, two Pyro and six Modify expressions used an unavailable historical `pagermaid.scheduler` or `pagermaid.bot` receiver. Each of those eight resolves to a non-listener decorator on the corresponding candidate.

**Three Pyro declarations use ignored options.** `listusernames/main.py:7` and `vctools/main.py:9` pass `admins_only=True`. `xinjingdailybot_ipc/main.py:421` passes `usage=`. All three bind to `listener(**args)`. The baseline and candidate dispatchers leave these options without an effect on registration, authorization filters or help text. [Catalog declarations](https://github.com/TeamPGM/PagerMaid_Plugins_Pyro/tree/cc82a684c63381abfa87738621e9515865f3c64a)

A static history check covered all 37 distinct `pagermaid/listener.py` blobs in the 197 commits reachable from the Pyro v1.5.14 baseline. Two early blobs assigned `args.get("admins_only", False)` to a local that was never read. All 37 discarded the key. The unused assignment disappeared in v1.0.2, before the two plugins first published the option in July 2022. None of the 37 listener implementations read `usage` or forwarded the whole options dictionary. No additional option behavior was established by this history. [v1.0.0](https://github.com/TeamPGM/PagerMaid-Pyro/blob/5d8f863585fc58931157a41e1fc03ed439156ddd/pagermaid/listener.py#L42) · [v1.0.2](https://github.com/TeamPGM/PagerMaid-Pyro/blob/fade059e80d77c09922b479f01d4b487137dfa15/pagermaid/listener.py#L90) · [v1.5.14](https://github.com/TeamPGM/PagerMaid-Pyro/blob/35fff9bd735c0bc07f524133e19029cea6821058/pagermaid/listener.py#L140)

## Running the audit

From the repository root, run `python build.py all` to generate both standalone projects. Obtain the two reference trees at the commits above and save the four module ZIPs in their original archive layouts. The examples place the reference trees in a sibling `references` directory and the ZIPs and JSON results in a sibling `snapshots` directory. Both directories can be located elsewhere. [Pyro reference ZIP](https://codeload.github.com/TeamPGM/PagerMaid-Pyro/zip/35fff9bd735c0bc07f524133e19029cea6821058) · [Modify reference ZIP](https://codeload.github.com/TeamPGM/PagerMaid-Modify/zip/96b7e623bb036e7f193debd30c85d6c8b2a8aaf0)

Activate the environment with the corresponding release's pinned dependencies before each command, or pass its interpreter with `--python`.

```sh
python tests/legacy_plugins/check.py --backend pyro --candidate ../references/pyro-control --reference ../references/PagerMaid-Pyro --archive ../snapshots/pyro.zip --asset-archive ../snapshots/asset-pyro.zip --report ../snapshots/pyro-report.json --require-all
python tests/legacy_plugins/check.py --backend modify --candidate ../references/modify-control --reference ../references/PagerMaid-Modify --archive ../snapshots/modify.zip --asset-archive ../snapshots/asset-modify.zip --report ../snapshots/modify-report.json --require-all
```

Specify `--candidate` for this historical control program. The JSON `imports` keys use `module:name` for from-imports and `module:` for plain imports. `decorators.sites` gives each declaration's archive-relative path, line, spelling, resolved origin and binding result on both releases. `decorators.shapes`, `methods_by_scope`, `expansions` and `option_access_changes` summarize the evidence. A dynamic expansion or unresolved receiver is recorded separately. The public signatures and option-read source locations are in each release's `decorator_api` entry.

The offline child blocks external I/O and process launches, excludes the opposite SDK and substitutes native registration bookkeeping for SDK session construction. Three individually reviewed, digest-checked plugin sources ran. The two published `1A2B` handlers returned the expected start, duplicate-start and stop replies. The archived Modify `hyperlink(context)` callback returned both expected edits. All replies went to an in-memory mock. The other published callbacks, plugin-specific dependencies and live Telegram behavior were outside the runtime checks.
