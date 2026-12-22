# RustMaid instance services

`Services::open(data_dir)?` accepts the instance's **data directory**. Cloning the handle shares its SQLite connection. Independent handles and the legacy Python client can also open the same database. Transactions that change a value acquire a SQLite writer lock before reading its old value.

```rust
use pagermaid_model::{Action, Event};
use pagermaid_services::Services;

fn builtin_actions(services: &Services, event: &Event) -> anyhow::Result<Vec<Action>> {
    services.handle(event)
}
```

The application adapter opens the instance root, registers the built-ins alongside plugins, and decodes each generation's command catalog once with `commands(wire)`. Each invocation receives that generation's `Commands`. Async app reloads can call `configured_registrations().await?` to read localized metadata on a blocking worker. The dispatcher calls `rules(event, commands).await?` before routing and `invoke(registration, event, arguments, commands).await?` for a matched built-in. For `status`, the dispatcher supplies its connection state, Telegram layer and process uptime to `status(event, arguments, commands, snapshot).await?`. Async rules lookups and command mutations run in blocking workers. `Rules.sudo` contains exact permission names for the eligible sender or chat. The normal dispatcher checks the selected registration's `permission_name()`. The app can use `accepts_builtin_event` for its additional built-in callbacks. `prefix` requires an outgoing owner command. Each `sudo` subcommand carries its historical `system.<subcommand>` permission.

The built-ins are `help`, `help_raw`, `status`, `sysinfo`, `ping`, `id`, `time`, `lang`, `prefix`, `alias` and `sudo`. Responses edit an outgoing message or reply to an incoming sudo command in its topic. The status overview reports CPU and RAM for the process and the system, swap usage, platform, kernel, runtime and the current registration count. The elapsed process time is expressed in full calendar years, months and days in UTC. `sudo add` and `sudo remove` accept an optional numeric peer ID. When a command replies to a message without specifying an ID, the host verifies both messages in the same chat and topic and uses the sender of the replied-to message. Without a reply, the default target is the current chat.

Prefix, help and status messages use `PGM_LANGUAGE` ahead of `application_language` in `data/config.yml`. A fresh instance uses the template's `zh-cn`. An instance without either setting retains its established English messages. Built-in help uses catalog descriptions and parameters, and plugin help preserves the plugin author's text. The app's separate health API retains its machine-readable fields.

The world clock accepts an ISO country code, country name, IANA zone, or numeric UTC offset. Country names and first-zone ordering use the public-domain IANA 2026f `iso3166.tab` and `zone.tab` tables. Jiff applies the zone's actual rules at the requested instant. Numeric offsets are clamped to −12 through +12 hours. With no argument, `time` uses `application_region` (`PGM_REGION`), or the configured time zone if the region is absent. The date and time follow `date_form` and `time_form`, with their historical `PGM_DATE_FORM` and `PGM_TIME_FORM` overrides.

`lang` shows the effective language and available catalogs. Only an owner command can persist `application_language`. The update checks the current YAML and preserves other settings, including values referenced by YAML anchors. `PGM_LANGUAGE` continues to control the running language when set. `sysinfo` samples the OS, kernel, uptime, CPU, memory, swap and the filesystem containing the data directory. Host measurements run after releasing the SQLite lock.

## Data layout and migration

| Data | Behavior |
| --- | --- |
| `data/data.sqlite` | Adds the `pm_*` service schema in one transaction. Keeps SqliteDict's existing `unnamed(key,value)` table, third-party tables and `PRAGMA user_version`. Unsupported service schema versions stop startup. |
| Legacy plugin values | Stay byte-for-byte in their original SQLite rows. The compatibility host can exchange them with `legacy_get_raw`, `legacy_put_raw` and `legacy_delete`. Only trusted callers may use this shared namespace. |
| Prefixes, sudo and ignored groups | The live SqliteDict keys are `pagermaid.command_prefixes`, `sudo_enable`, `sudo_list` and `ignore_groups.sub`. Rust reads only the expected primitive types and writes Python-readable pickles. Invalid prefix data retains its original bytes until explicit repair. |
| `data/alias.json`, `data/gm_policy.csv` | Import the existing files without rewriting them. Subsequent changes update the indexed SQLite tables and atomically publish the corresponding compatibility file. A committed pending publication is retried when the service reopens. External file changes are reloaded. If a pending update conflicts with an independent file edit, both versions are preserved and the service reports the conflicting filename. |
| `data/config.yml` | Continues to supply the deployment YAML. An explicit update atomically writes the complete mapping, preserving unknown keys and values. Updating YAML can change its comments and formatting. Consumers apply their own environment overrides. |
| Plugin state | Package enablement remains the application's existing `.disabled` filename convention. Recorded legacy dialects use `plugin_origins.json`, then `plugin_dialects.json`, then YAML overrides. SQLite KV values, plugin settings and one-shot timers are scoped by plugin identity. The app's Wasm adapter also maintains its own callback checkpoints. |

For native values, supply the identity from the host registration to `kv_get/kv_put/kv_delete` and `plugin_setting`. The compatibility host's unrestricted pickle access and account configuration are separate trusted interfaces. A timer with the same plugin and key replaces its predecessor. `take_due(through_unix_ms, limit)` claims and removes a bounded batch in one transaction in deadline, plugin and key order. The host dispatches each returned callback. A process failure after that transaction may drop a timer. The queue does not replay callbacks whose external effects are unknown.

## Trusted app administration

The app calls `Builtins::admin(operation, params)` after applying its own access controls. The Web console exposes its selected operations. Config values can contain credentials.

| Operation | Parameters and result |
| --- | --- |
| `aliases`, `aliases.set` | Get the original-command-to-spelling mapping, or replace it using `{"aliases":{"status":"st"}}`. |
| `groups`, `group.set`, `groups.clear` | List saved ignored IDs as rows, update `{"id":-123,"ignored":true}`, or clear the list. The stored rows use their numeric ID for the display title. Live Telegram dialog enumeration belongs to the account adapter. |
| `prefixes`, `prefixes.set` | Get active prefixes or apply `{"action":"add","values":["!"]}`. Other actions are `set`, `remove` and `reset`. |
| `sudo`, `sudo.set`, `sudo.member` | Get enabled status and members, set `{"enabled":true}` or update `{"id":123,"enabled":true}`. |
| `policy.role`, `policy.permission` | Add or remove a role or literal permission using `subject`, `enabled` and `role` or `permission`. A permission beginning with `-` is an ejection. |
| `config.get`, `config.set`, `config.delete` | Read, write or delete a top-level YAML `key`. Set also requires a JSON `value`. |
| `plugin.dialects`, `plugin.dialect` | Get resolved dialects, or update a recorded `plugin` with `dialect` set to `pyro`, `modify` or null. |
| `kv.get`, `kv.put`, `kv.delete` | Use `plugin` and `key`. Put takes a string `value`. |
| `setting.get`, `setting.set` | Use `plugin` and `key`. Set takes a string `value` or null to remove it. |
| `timer.set`, `timer.cancel` | Use `plugin` and `key`. Set takes an unsigned `delay_ms`. |
| `timers.take_due` | Claim at most `limit` SQLite timers due through `through_ms` (current time by default). The caller delivers the returned keys. |

## Backup and restore

Use the application's offline `backup` command for the instance before upgrading. The archive includes deployment configuration and plugin files alongside a SQLite snapshot that incorporates committed WAL pages. Keep that archive private. To rehearse rollback, restore it into a separate stopped instance and inspect the settings, original plugin rows and package files before moving the account. Stop the active instance before restoring onto its data directory. The service migration keeps third-party objects in their original SQLite encoding.

```sh
rustmaid --root ./instance backup ./before-services.tar.gz
rustmaid --root ./rehearsal restore ./before-services.tar.gz
```

In chat, the owner can run `,backup` using the instance鈥檚 configured prefix. This writes `pagermaid_backup.tar.gz` next to `data/` and `plugins/`. The chat snapshot skips the deployment configuration, top-level Telegram session files, process locks and historical top-level media exclusions. It only edits the command with a receipt, including when a log channel is configured.

To restore, reply to the latest receipt with `,recovery` in the same chat and topic during the same service run. The account verifies both messages and the supervisor checks the local archive鈥檚 contents. The supervisor drains the old service, installs the verified copy under the instance and session locks, then starts the account, plugins and Web console again. A replaced archive, an attachment from Telegram, or a receipt from an earlier run requires the offline `restore` procedure above.

## Verification

`cargo test -p pagermaid-services` exercises adoption of a real legacy SqliteDict database, permission boundaries, live changes from a second connection, concurrent writers, scoped settings, duplicate timer claims and interrupted compatibility-file publication. The app adapter's tests cover overlapping generations and Web administration. Localization probes exercise the production template, missing settings and environment overrides in separate processes. Clock tests use fixed winter and summer instants. System information tests compare the reply with actual OS readings, and language tests reopen the instance after modifying only its language setting.

The 16 KiB fixture in `tests/fixtures/sqlitedict-2.1.0.sqlite` was written with CPython and the repository's pinned SqliteDict 2.1.0, using its default encoder. It contains a tuple of Unicode prefixes, signed sudo peer IDs, historic string-form ignored IDs, plugin preferences and an instance of a plugin-defined Python class. A separate SQLite table contains an opaque blob and the database's original user version is 37.
