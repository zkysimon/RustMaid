//! Language snapshots for one command. Lookups preserve catalog text and its
//! placeholders verbatim; the command supplies the values and English fallback.

use std::{collections::BTreeMap, fs, io, path::Path, sync::LazyLock};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::Services;

type Strings = BTreeMap<String, String>;

fn strings(source: &[u8]) -> Option<Strings> {
    let map: serde_yaml_ng::Mapping = serde_yaml_ng::from_slice(source).ok()?;
    Some(
        map.into_iter()
            .filter_map(|(key, value)| Some((key.as_str()?.to_owned(), value.as_str()?.to_owned())))
            .collect(),
    )
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
enum Builtin {
    #[default]
    En,
    ZhCn,
    ZhTw,
    Ja,
}

impl Builtin {
    fn named(name: &str) -> Option<Self> {
        match name {
            "en" => Some(Self::En),
            "zh-cn" => Some(Self::ZhCn),
            "zh-tw" => Some(Self::ZhTw),
            "ja" => Some(Self::Ja),
            _ => None,
        }
    }

    fn source(self) -> &'static [u8] {
        match self {
            Self::En => include_bytes!("../../../languages/built-in/en.yml"),
            Self::ZhCn => include_bytes!("../../../languages/built-in/zh-cn.yml"),
            Self::ZhTw => include_bytes!("../../../languages/built-in/zh-tw.yml"),
            Self::Ja => include_bytes!("../../../languages/built-in/ja.yml"),
        }
    }

    fn entries(self) -> &'static Strings {
        static EN: LazyLock<Strings> = LazyLock::new(|| Builtin::En.parse());
        static CN: LazyLock<Strings> = LazyLock::new(|| Builtin::ZhCn.parse());
        static TW: LazyLock<Strings> = LazyLock::new(|| Builtin::ZhTw.parse());
        static JA: LazyLock<Strings> = LazyLock::new(|| Builtin::Ja.parse());
        match self {
            Self::En => &EN,
            Self::ZhCn => &CN,
            Self::ZhTw => &TW,
            Self::Ja => &JA,
        }
    }

    fn parse(self) -> Strings {
        strings(self.source()).expect("invalid bundled RustMaid language catalog")
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum Table {
    Builtin(Builtin),
    File(Strings),
}

impl Table {
    fn get(&self, key: &str) -> Option<&str> {
        let entries = match self {
            Self::Builtin(b) => b.entries(),
            Self::File(map) => map,
        };
        match entries.get(key) {
            // Older custom catalogs use one translation for native and SDK receipts.
            None if key == "restart_complete_native" => entries.get("restart_complete"),
            None if key == "help_raw_des" => entries.get("help_des"),
            value => value,
        }
        .map(String::as_str)
    }

    fn read(path: &Path, bundled: Option<Builtin>) -> Option<Self> {
        match fs::read(path) {
            Ok(bytes) => {
                if let Some(b) = bundled.filter(|b| bytes == b.source()) {
                    Some(Self::Builtin(b))
                } else {
                    strings(&bytes).map(Self::File)
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => bundled.map(Self::Builtin),
            Err(_) => None,
        }
    }
}

/// With no language setting, return the caller's established English text.
/// With a setting, fall back per key from the selected catalog to English.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Catalog {
    selected: Option<Table>,
    english: Option<Table>,
}

impl Catalog {
    /// Resolve catalogs under the instance root. A configured custom language
    /// can use languages/built-in/custom.yml or the mounted languages/custom.yml.
    pub fn load(root: &Path, language: Option<&str>) -> Self {
        let Some(name) = language else {
            return Self::default();
        };
        let languages = root.join("languages");
        let directory = languages.join("built-in");
        let english = Table::read(&directory.join("en.yml"), Some(Builtin::En));
        let selected = if name == "en"
            || name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            None
        } else {
            let selected =
                Table::read(&directory.join(format!("{name}.yml")), Builtin::named(name));
            if selected.is_none() && name == "custom" {
                Table::read(&languages.join("custom.yml"), None)
            } else {
                selected
            }
        };
        let english = english.unwrap_or(Table::Builtin(Builtin::En));
        // Parse bundled tables once on the loading worker. Text lookup in an async
        // command then only reads in-memory maps, including after wire transfer.
        Builtin::En.entries();
        if let Some(Table::Builtin(b)) = &selected {
            b.entries();
        }
        Self {
            selected,
            english: Some(english),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.english.is_some()
    }

    pub fn text<'a>(&'a self, key: &str, fallback: &'a str) -> &'a str {
        let Some(english) = &self.english else {
            return fallback;
        };
        self.selected
            .as_ref()
            .and_then(|t| t.get(key))
            .or_else(|| english.get(key))
            .or_else(|| Builtin::En.entries().get(key).map(String::as_str))
            .unwrap_or(fallback)
    }
}

impl Services {
    /// Read PGM_LANGUAGE ahead of application_language in the current instance.
    /// Like config(), this is synchronous. Async callers load once on a blocking worker.
    pub fn language(&self) -> Result<Catalog> {
        let language = self.language_name()?;
        let data = &self.0.dir;
        Ok(Catalog::load(
            data.parent().unwrap_or(data),
            language.as_deref(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_catalogs_match_before_fallback_and_keep_template_arguments() {
        let placeholder = regex::Regex::new(r"\{[a-z_]+\}").unwrap();
        let arguments = |s: &str| {
            let mut names: Vec<_> = placeholder
                .find_iter(s)
                .map(|m| m.as_str().to_owned())
                .collect();
            names.sort();
            names
        };
        let english = Builtin::En.entries();
        for code in ["en", "zh-cn", "zh-tw", "ja"] {
            let source = Builtin::named(code).unwrap().source();
            let raw: serde_yaml_ng::Mapping = serde_yaml_ng::from_slice(source).unwrap();
            let entries = strings(source).unwrap();
            assert_eq!(raw.len(), entries.len(), "{code}: non-string key or value");
            assert_eq!(
                entries.keys().collect::<Vec<_>>(),
                english.keys().collect::<Vec<_>>(),
                "{code}"
            );
            for (key, value) in &entries {
                assert!(
                    key == "status_uptime_separator" || !value.trim().is_empty(),
                    "{code}: {key}"
                );
                assert_eq!(arguments(value), arguments(&english[key]), "{code}: {key}");
                assert!(
                    !placeholder.replace_all(value, "").contains(['{', '}']),
                    "{code}: {key}"
                );
            }
        }
        // These include SDK-only lookups and names assembled dynamically.
        for key in [
            "start",
            "save_id",
            "msg_ValueError",
            "profile_entity_info",
            "restart_complete",
            "restart_complete_native",
            "ghost_e_exist",
            "ghost_e_noexist",
            "deny_e_exist",
            "deny_e_noexist",
            "sp_des",
            "yp_des",
            "selfprune_parameters",
            "yourprune_parameters",
            "pingdc_1",
            "pingdc_2",
            "pingdc_3",
            "pingdc_4",
            "pingdc_5",
        ] {
            assert!(english.contains_key(key), "{key}");
        }
        let example = strings(include_bytes!("../../../languages/custom.yml.example")).unwrap();
        assert!(!example.is_empty());
        for (key, value) in example {
            assert_eq!(arguments(&value), arguments(&english[&key]), "{key}");
        }
    }

    #[test]
    fn shipped_catalogs_preserve_the_prefix_placeholder_and_fallbacks() {
        let root = tempfile::tempdir().unwrap();
        for name in ["en", "zh-cn", "zh-tw", "ja"] {
            let catalog = Catalog::load(root.path(), Some(name));
            let expected = strings(Builtin::named(name).unwrap().source()).unwrap();
            assert_eq!(
                catalog.text("prefix_next", "fallback"),
                expected["prefix_next"]
            );
            assert!(catalog.text("prefix_next", "").contains("{command}"));
            assert_eq!(catalog.text("uslog_success", ""), expected["uslog_success"]);
            assert!(catalog
                .text("restart_complete_native", "")
                .contains("RustMaid"));
            assert!(catalog.text("restart_complete", "").contains("PagerMaid"));
            assert_eq!(
                catalog.text("missing", "Unknown command."),
                "Unknown command."
            );
        }
        assert_eq!(
            Catalog::load(root.path(), None).text("bio_set", "Biography updated."),
            "Biography updated."
        );
        assert_eq!(
            Catalog::load(root.path(), Some("missing")).text("bio_set", ""),
            Builtin::En.entries()["bio_set"]
        );
    }

    #[test]
    fn selected_custom_catalog_and_instance_english_fallback() {
        let root = tempfile::tempdir().unwrap();
        let languages = root.path().join("languages");
        fs::create_dir_all(languages.join("built-in")).unwrap();
        fs::write(
            languages.join("custom.yml"),
            "prefix_next: '{command} → next'\nrestart_complete: 'Back online.'\n",
        )
        .unwrap();
        fs::write(
            languages.join("built-in/en.yml"),
            "uslog_success: 'Saved to the log.'\n",
        )
        .unwrap();
        let custom = Catalog::load(root.path(), Some("custom"));
        assert_eq!(custom.text("prefix_next", ""), "{command} → next");
        assert_eq!(custom.text("uslog_success", ""), "Saved to the log.");
        assert_eq!(custom.text("restart_complete_native", ""), "Back online.");
        fs::write(
            languages.join("built-in/custom.yml"),
            "bio_set: 'Biography saved.'\n",
        )
        .unwrap();
        assert_eq!(
            Catalog::load(root.path(), Some("custom")).text("bio_set", ""),
            "Biography saved."
        );
    }
}
