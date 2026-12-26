use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use anyhow::{anyhow, Context, Result};
use pagermaid_model::{FormattedText, TextStyle};
use rusqlite::{params, Connection};
use serde_json::{Map, Value};

use crate::{clock, files, i18n::Catalog, invalid, Services};

use files::{stamp, Stamp};

pub(crate) struct ConfigFile {
    path: PathBuf,
    stamp: Option<Stamp>,
    content: Option<Vec<u8>>,
    values: Map<String, Value>,
    disabled: Option<BTreeSet<String>>,
}

impl ConfigFile {
    pub(crate) fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("config.yml");
        let mut doc = Self {
            path,
            stamp: None,
            content: None,
            values: Map::new(),
            disabled: Some(BTreeSet::new()),
        };
        doc.refresh(true)?;
        Ok(doc)
    }

    fn cache(&mut self, content: Option<Vec<u8>>, values: Map<String, Value>) {
        self.disabled = match values.get("disabled_cmd") {
            None | Some(Value::Null) => Some(BTreeSet::new()),
            Some(Value::Array(names)) => names
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect(),
            _ => None,
        };
        self.values = values;
        self.content = content;
    }

    fn refresh(&mut self, strict: bool) -> Result<()> {
        let latest = stamp(&self.path)?;
        if strict || self.stamp != latest {
            let content = files::read(&self.path)?;
            if self.content != content {
                let values = match content.as_deref() {
                    None => Map::new(),
                    Some(bytes) => serde_yaml_ng::from_slice(bytes)
                        .context("expected a YAML mapping in data/config.yml")?,
                };
                self.cache(content, values);
            }
            self.stamp = latest;
        }
        Ok(())
    }

    /// Preserve unrelated YAML text on ordinary block/flow scalar edits. For a
    /// complex value (e.g. a shared anchor), edit the parsed YAML tree instead.
    /// Comparing complete documents prevents a nested key or an alias target
    /// from being accidentally changed by a textual replacement.
    fn encode_language(&self, code: &str) -> Result<Vec<u8>> {
        const KEY: &str = "application_language";
        let bytes = self.content.as_deref().unwrap_or_default();
        let mut document: serde_yaml_ng::Value = if self.content.is_some() {
            serde_yaml_ng::from_slice(bytes)?
        } else {
            serde_yaml_ng::Value::Mapping(Default::default())
        };
        let mapping = document
            .as_mapping_mut()
            .context("expected a mapping in data/config.yml")?;
        let existed = mapping.insert(KEY.into(), code.into()).is_some();
        if language_code(code) {
            if let Ok(source) = std::str::from_utf8(bytes) {
                static SCALAR: LazyLock<regex::Regex> = LazyLock::new(|| {
                    regex::Regex::new(concat!(
                        r#"(?m)(?:(?P<block>^\u{feff}?)|[,{][ \t]*)"#,
                        r#"(?:application_language|"application_language"|'application_language')[ \t]*:[ \t]*"#,
                        r#"["']?(?P<value>[a-zA-Z0-9_-]+)"#,
                    )).expect("valid language scalar pattern")
                });
                let mut edited = source.to_owned();
                if !existed {
                    let newline = if source.contains("\r\n") {
                        "\r\n"
                    } else {
                        "\n"
                    };
                    if !source.is_empty() && !source.ends_with('\n') {
                        edited.push_str(newline);
                    }
                    edited.push_str(&format!("{KEY}: {code}{newline}"));
                } else if let Some(old) = SCALAR
                    .captures_iter(source)
                    .max_by_key(|caps| caps.name("block").is_some())
                    .and_then(|caps| caps.name("value"))
                {
                    edited.replace_range(old.range(), code);
                }
                if serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&edited)
                    .ok()
                    .as_ref()
                    == Some(&document)
                {
                    return Ok(edited.into_bytes());
                }
            }
        }
        Ok(serde_yaml_ng::to_string(&document)?.into_bytes())
    }

    fn update(&mut self, key: &str, value: Option<&Value>) -> Result<bool> {
        if key.trim().is_empty() {
            return Err(invalid("A configuration key is required."));
        }
        // The caller refreshed under the SQLite writer lock. Keep the last
        // published configuration if serialization or publication fails.
        let mut current = self.values.clone();
        if key == "disabled_cmd" {
            if let Some(v) = value.filter(|v| !v.is_null()) {
                serde_json::from_value::<Vec<String>>(v.clone())
                    .map_err(|_| invalid("disabled_cmd must be a list of strings."))?;
            }
        }
        let changed = match value {
            Some(v) => current.insert(key.to_owned(), v.clone()).as_ref() != Some(v),
            None => current.remove(key).is_some(),
        };
        if changed {
            let encoded = match (key, value) {
                ("application_language", Some(Value::String(code))) => {
                    self.encode_language(code)?
                }
                _ => serde_yaml_ng::to_string(&current)?.into_bytes(),
            };
            self.publish(current, encoded)?;
        }
        Ok(changed)
    }

    fn publish(&mut self, current: Map<String, Value>, encoded: Vec<u8>) -> Result<()> {
        files::publish_config(&self.path, &encoded, self.content.as_deref())?;
        self.cache(Some(encoded), current);
        self.stamp = stamp(&self.path)?;
        Ok(())
    }
}

fn language_code(code: &str) -> bool {
    !code.is_empty()
        && code
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn available_languages(root: &Path) -> Result<BTreeSet<String>> {
    let mut codes = BTreeSet::from(["en", "ja", "zh-cn", "zh-tw"].map(str::to_owned));
    let dir = root.join("languages");
    match fs::read_dir(dir.join("built-in")) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) == Some("yml") && path.is_file() {
                    if let Some(code) = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| language_code(s))
                    {
                        codes.insert(code.to_owned());
                    }
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("read installed language list"),
    }
    if dir.join("custom.yml").is_file() {
        codes.insert("custom".into());
    }
    Ok(codes)
}

pub(crate) fn aliases(db: &Connection) -> Result<BTreeMap<String, String>> {
    let mut stmt = db.prepare("SELECT command, alias FROM pm_aliases ORDER BY command")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn check_alias(command: &str, spelling: &str) -> Result<()> {
    if [command, spelling]
        .into_iter()
        .any(|s| s.trim().is_empty() || s.chars().any(char::is_control))
    {
        return Err(invalid("Alias names must have a visible command spelling."));
    }
    if spelling.starts_with('/') {
        return Err(invalid("A leading / is reserved for sudo commands."));
    }
    Ok(())
}

pub(crate) fn set_alias(db: &Connection, command: &str, spelling: &str) -> Result<()> {
    check_alias(command, spelling)?;
    db.execute(
        "INSERT INTO pm_aliases (command, alias) VALUES (?1, ?2)
        ON CONFLICT(command) DO UPDATE SET alias=excluded.alias",
        params![command, spelling],
    )?;
    Ok(())
}

impl Services {
    pub fn aliases(&self) -> Result<BTreeMap<String, String>> {
        self.transaction(rusqlite::TransactionBehavior::Deferred, Some(true), aliases)
    }

    pub fn replace_aliases(&self, values: &BTreeMap<String, String>) -> Result<()> {
        self.write_mirrored(|db| {
            db.execute("DELETE FROM pm_aliases", [])?;
            for (name, spelling) in values {
                set_alias(db, name, spelling)?;
            }
            // A reset to an empty mapping can also repair a malformed source file.
            db.execute("UPDATE pm_mirrors SET dirty=1 WHERE name='alias.json'", [])?;
            Ok(())
        })
    }

    pub fn set_alias(&self, name: &str, spelling: &str) -> Result<()> {
        self.write_mirrored(|db| set_alias(db, name, spelling))
    }

    pub fn delete_alias(&self, name: &str) -> Result<bool> {
        self.write_mirrored(|db| {
            Ok(db.execute("DELETE FROM pm_aliases WHERE command=?1", [name])? != 0)
        })
    }

    fn with_config<T>(
        &self,
        strict: bool,
        f: impl FnOnce(&mut ConfigFile) -> Result<T>,
    ) -> Result<T> {
        let mut config = self
            .0
            .config
            .lock()
            .map_err(|_| anyhow!("configuration cache lock poisoned"))?;
        config.refresh(strict)?;
        f(&mut config)
    }

    /// Raw deployment YAML. Endpoint-specific environment overrides belong to
    /// the consumer. Account secrets are never returned by in-chat commands.
    pub fn config(&self) -> Result<Value> {
        self.with_config(true, |config| Ok(Value::Object(config.values.clone())))
    }

    /// Resolve the effective locale without cloning unrelated account credentials.
    pub fn language_name(&self) -> Result<Option<String>> {
        if let Ok(name) = env::var("PGM_LANGUAGE") {
            return Ok(Some(name));
        }
        self.with_config(true, |config| {
            Ok(config
                .values
                .get("application_language")
                .and_then(Value::as_str)
                .map(str::to_owned))
        })
    }

    pub(crate) fn clock_settings(&self) -> Result<clock::Settings> {
        self.with_config(true, |config| {
            Ok(clock::Settings::from_config(&config.values))
        })
    }

    /// Invoked within the admitted command's SQLite writer transaction. Calling
    /// set_config here would take the same database lock a second time.
    pub(crate) fn language_command(
        &self,
        arguments: &str,
        language: &Catalog,
    ) -> Result<FormattedText> {
        let root = self.0.dir.parent().unwrap_or(&self.0.dir);
        let available = available_languages(root)?;
        let requested = arguments.trim();
        self.with_config(true, |config| {
            let forced = env::var("PGM_LANGUAGE").ok();
            let current = forced
                .as_deref()
                .or_else(|| {
                    config
                        .values
                        .get("application_language")
                        .and_then(Value::as_str)
                })
                .unwrap_or("en");
            let label = language.text("lang_current_lang", "The current language is");
            let mut text = FormattedText::new();
            if !available.contains(requested) {
                let all = language.text("lang_all_lang", "All available languages are");
                let separator = if all.ends_with([':', '：', ' ']) {
                    ""
                } else {
                    " "
                };
                text.styled(TextStyle::Bold, label);
                text.push(" ");
                text.styled(TextStyle::Code, current);
                text.push("\n\n");
                text.styled(TextStyle::Bold, all);
                text.push(separator);
                for (index, name) in available.iter().enumerate() {
                    if index > 0 {
                        text.push(language.text("lang_separator", "，"));
                    }
                    text.styled(TextStyle::Code, name);
                }
                return Ok(text);
            }
            let already_active = current == requested;
            config.update(
                "application_language",
                Some(&Value::String(requested.to_owned())),
            )?;
            if let Some(active) = forced.as_deref().filter(|active| *active != requested) {
                text.push(language.text("lang_saved", "application_language ="));
                text.push(" ");
                text.styled(TextStyle::Code, requested);
                text.push("\n");
                text.styled(TextStyle::Bold, label);
                text.push(" ");
                text.styled(TextStyle::Code, active);
                text.push(" (PGM_LANGUAGE)");
                return Ok(text);
            }
            if already_active {
                text.styled(TextStyle::Bold, label);
                text.push(" ");
                text.styled(TextStyle::Code, requested);
                return Ok(text);
            }
            text.push(language.text("lang_change_to", "The language has been switched to"));
            text.push(" ");
            text.styled(TextStyle::Code, requested);
            Ok(text)
        })
    }

    pub fn set_config(&self, key: &str, value: &Value) -> Result<()> {
        self.write(|_| self.with_config(true, |config| config.update(key, Some(value)).map(|_| ())))
    }

    /// Edit the owner's additional feeds under the same SQLite writer lock and
    /// file comparison as config.set. The catalog caller supplies a normalized URL.
    pub fn change_plugin_source(&self, url: &str, add_dialect: Option<&str>) -> Result<bool> {
        if add_dialect.is_some_and(|kind| !matches!(kind, "pyro" | "modify")) {
            return Err(invalid("Expected pyro or modify."));
        }
        const KEY: &str = "plugin_catalog_remotes";
        self.write(|_| {
            self.with_config(true, |config| {
                let mut rows: Vec<(String, String)> = config
                    .values
                    .get(KEY)
                    .map(|v| serde_json::from_value(v.clone()))
                    .transpose()?
                    .unwrap_or_default();
                let same_url = |s: &str| s.trim_end_matches('/') == url.trim_end_matches('/');
                let before = rows.len();
                if let Some(kind) = add_dialect {
                    // An old component-only row is inert; it must not prevent
                    // adding the same URL later as a real Python feed.
                    let exists = rows
                        .iter()
                        .any(|(s, old)| same_url(s) && matches!(old.as_str(), "pyro" | "modify"));
                    if !exists {
                        rows.push((url.to_owned(), kind.to_owned()));
                    }
                } else {
                    rows.retain(|(s, _)| !same_url(s));
                }
                if rows.len() == before {
                    return Ok(false);
                }
                let mut current = config.values.clone();
                current.insert(KEY.into(), serde_json::to_value(rows)?);
                if add_dialect.is_none()
                    && current
                        .get("plugin_preferred_source")
                        .and_then(Value::as_str)
                        .is_some_and(same_url)
                {
                    current.remove("plugin_preferred_source");
                }
                let encoded = serde_yaml_ng::to_string(&current)?.into_bytes();
                config.publish(current, encoded)?;
                Ok(true)
            })
        })
    }

    pub fn delete_config(&self, key: &str) -> Result<bool> {
        self.write(|_| self.with_config(true, |config| config.update(key, None)))
    }

    pub(crate) fn disabled(&self, strict: bool) -> Result<BTreeSet<String>> {
        self.with_config(strict, |config| {
            config
                .disabled
                .clone()
                .context("disabled_cmd must be a list of commands")
        })
    }
}
