-- Keep SqliteDict's key/value representation and every pre-existing table.
CREATE TABLE IF NOT EXISTS unnamed (key TEXT PRIMARY KEY, value BLOB);
CREATE TABLE pm_services_schema (version INTEGER PRIMARY KEY);
CREATE TABLE pm_mirrors (name TEXT PRIMARY KEY, content BLOB, dirty INTEGER NOT NULL CHECK (dirty IN (0,1)));
CREATE TABLE pm_aliases (command TEXT PRIMARY KEY, alias TEXT NOT NULL);
CREATE TABLE pm_roles (subject TEXT NOT NULL, role TEXT NOT NULL, PRIMARY KEY (subject, role));
CREATE TABLE pm_policy (
    subject TEXT NOT NULL, permission TEXT NOT NULL, action TEXT NOT NULL, effect TEXT NOT NULL,
    PRIMARY KEY (subject, permission, action, effect)
);
CREATE TABLE pm_plugin_settings (
    plugin TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (plugin, key)
);
-- Reserved on-disk v1 tables for compatibility with older binaries.
-- The Python-only host neither schedules nor consumes former guest callbacks.
CREATE TABLE pm_kv (
    plugin TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (plugin, key)
);
CREATE TABLE pm_timers (
    plugin TEXT NOT NULL, key TEXT NOT NULL, due_ms INTEGER NOT NULL, PRIMARY KEY (plugin, key)
);
CREATE INDEX pm_timers_due ON pm_timers (due_ms, plugin, key);

-- Record pending exports even if the process stops before publishing the files.
CREATE TRIGGER pm_alias_insert AFTER INSERT ON pm_aliases BEGIN UPDATE pm_mirrors SET dirty=1 WHERE name='alias.json'; END;
CREATE TRIGGER pm_alias_update AFTER UPDATE ON pm_aliases BEGIN UPDATE pm_mirrors SET dirty=1 WHERE name='alias.json'; END;
CREATE TRIGGER pm_alias_delete AFTER DELETE ON pm_aliases BEGIN UPDATE pm_mirrors SET dirty=1 WHERE name='alias.json'; END;
CREATE TRIGGER pm_role_insert AFTER INSERT ON pm_roles BEGIN UPDATE pm_mirrors SET dirty=1 WHERE name='gm_policy.csv'; END;
CREATE TRIGGER pm_role_delete AFTER DELETE ON pm_roles BEGIN UPDATE pm_mirrors SET dirty=1 WHERE name='gm_policy.csv'; END;
CREATE TRIGGER pm_policy_insert AFTER INSERT ON pm_policy BEGIN UPDATE pm_mirrors SET dirty=1 WHERE name='gm_policy.csv'; END;
CREATE TRIGGER pm_policy_delete AFTER DELETE ON pm_policy BEGIN UPDATE pm_mirrors SET dirty=1 WHERE name='gm_policy.csv'; END;
