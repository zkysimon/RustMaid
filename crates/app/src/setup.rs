//! First-run setup. Only called while holding the instance lock and before
//! publishing a new configuration. Keep credentials out of CLI args and logs.
use std::{
    env,
    io::{self, IsTerminal, Write},
    path::Path,
};

use anyhow::{ensure, Context, Result};

use crate::{cli::SetupArgs, instance::Instance};

mod migration;

pub use pagermaid_web::LANGUAGES;
const NAMES: [&str; 4] = ["简体中文", "繁體中文", "English", "日本語"];

#[derive(Default)]
pub struct Wizard {
    locale: usize,
}

fn read(prompt: &str, hidden: bool) -> io::Result<String> {
    if hidden {
        return rpassword::prompt_password(prompt);
    }
    print!("{prompt}");
    io::stdout().flush()?;
    let mut input = String::new();
    if io::stdin().read_line(&mut input)? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(input.trim().to_owned())
}

fn locale(value: &str) -> Option<usize> {
    LANGUAGES
        .iter()
        .position(|code| code.eq_ignore_ascii_case(value))
}

fn provided(name: &str) -> bool {
    env::var(name).is_ok_and(|v| !v.trim().is_empty())
}

fn choose_language(ask: &mut impl FnMut(&str, bool) -> io::Result<String>) -> io::Result<usize> {
    println!("RustMaid  /  选择语言  /  選擇語言  /  Choose language  /  言語を選択");
    for (i, code) in LANGUAGES.iter().enumerate() {
        println!("  {}. {} ({code})", i + 1, NAMES[i]);
    }
    loop {
        let answer = ask("[1]: ", false)?;
        if answer.is_empty() {
            return Ok(0);
        }
        if let Some(index) = locale(&answer) {
            return Ok(index);
        }
        if let Ok(index @ 1..=4) = answer.parse::<usize>() {
            return Ok(index - 1);
        }
        println!("请输入 1–4 / 請輸入 1–4 / Enter 1–4 / 1–4 を入力してください");
    }
}

impl SetupArgs {
    pub fn interactive(&self) -> bool {
        !self.non_interactive && io::stdin().is_terminal() && io::stdout().is_terminal()
    }
}

impl Wizard {
    pub fn open(&mut self, path: &Path, args: &SetupArgs) -> Result<Instance> {
        if args.migrate_from.is_none()
            && (path.join("data/config.yml").try_exists()?
                || path.join("config.yml").try_exists()?)
        {
            return Instance::open(path);
        }
        let language = args
            .language
            .as_deref()
            .and_then(locale)
            .or_else(|| env::var("PGM_LANGUAGE").ok().and_then(|code| locale(&code)));
        let interactive = args.interactive();
        self.locale = match language {
            Some(index) => index,
            None if interactive => choose_language(&mut read).context("read language choice")?,
            None => 0,
        };
        if let Some(source) = self.migration_source(path, args)? {
            return self.migrate(path, &source, args);
        }
        Instance::open_with_initializer(path, || self.build(interactive, provided, read))
    }

    fn build(
        &self,
        interactive: bool,
        provided: impl Fn(&str) -> bool,
        mut ask: impl FnMut(&str, bool) -> io::Result<String>,
    ) -> Result<String> {
        let i = self.locale;
        let mut config = include_str!("../../../config.gen.yml").to_owned();
        // Preserve comments, formatting and the original template's string types.
        let mut replace = |key: &str, initial: &str, value: &str| -> Result<()> {
            let marker = format!("{key}: \"{initial}\"");
            ensure!(
                config.contains(&marker),
                "missing {key} in configuration template"
            );
            let line = format!("{key}: {}", serde_json::to_string(value)?);
            config = config.replacen(&marker, &line, 1);
            Ok(())
        };
        replace("application_language", "zh-cn", LANGUAGES[i])?;
        if !interactive {
            return Ok(config);
        }
        println!(
            "{}",
            [
                "凭据将保存在本机的 data/config.yml 中，请妥善保管。",
                "憑證會儲存在本機的 data/config.yml 中，請妥善保管。",
                "Credentials are saved locally in data/config.yml. Keep it private.",
                "認証情報を端末の data/config.yml に保存します。安全に保管してください。",
            ][i]
        );

        self.credentials(&provided, &mut ask, &mut replace)?;
        if !provided("WEB_SECRET_KEY") {
            if let Some(key) = self.web_key(&mut ask)? {
                replace("  secret_key", "RANDOM_STRING_HERE", &key)?;
                config = config.replacen("  enable: false", "  enable: true", 1);
            }
        }
        Ok(config)
    }

    fn web_key(
        &self,
        mut ask: impl FnMut(&str, bool) -> io::Result<String>,
    ) -> Result<Option<String>> {
        let i = self.locale;
        let prompt = [
            "输入密钥以启用 Web 面板（至少 32 字节，回车不启用）: ",
            "輸入密鑰以啟用 Web 面板（至少 32 位元組，按 Enter 不啟用）: ",
            "Set a key to enable the web console (32+ bytes, Enter to leave off): ",
            "Web 画面を有効にするキー（32 バイト以上、Enter で無効のまま）: ",
        ][i];
        loop {
            let key = ask(prompt, true)?;
            if key.is_empty() {
                return Ok(None);
            }
            if key.trim() == key && key.len() >= 32 && !key.chars().any(char::is_control) {
                return Ok(Some(key));
            }
            println!(
                "{}",
                [
                    "请使用至少 32 字节的密钥，首尾不能有空格。",
                    "請使用至少 32 位元組的密鑰，開頭和結尾不能有空格。",
                    "Use at least 32 bytes without leading or trailing spaces.",
                    "前後に空白を入れず、32 バイト以上のキーを入力してください。",
                ][i]
            );
        }
    }

    fn credentials(
        &self,
        provided: impl Fn(&str) -> bool,
        mut ask: impl FnMut(&str, bool) -> io::Result<String>,
        mut replace: impl FnMut(&str, &str, &str) -> Result<()>,
    ) -> Result<()> {
        let i = self.locale;
        // Never copy deployment secrets from the environment into the instance.
        if !provided("API_ID") || !provided("API_HASH") {
            println!("Telegram  https://my.telegram.org/apps");
        }
        if !provided("API_ID") {
            loop {
                let answer = ask("  api_id: ", false)?;
                if let Ok(value @ 1..) = answer.parse::<i32>() {
                    replace("api_id", "ID_HERE", &value.to_string())?;
                    break;
                }
                println!(
                    "{}",
                    [
                        "请输入正整数。",
                        "請輸入正整數。",
                        "Enter a positive integer.",
                        "正の整数を入力してください。"
                    ][i]
                );
            }
        }
        if !provided("API_HASH") {
            loop {
                let answer = ask("  api_hash: ", true)?;
                let value = answer.trim();
                if value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
                    replace("api_hash", "HASH_HERE", value)?;
                    break;
                }
                println!(
                    "{}",
                    [
                        "api_hash 应为 32 位十六进制字符。",
                        "api_hash 應為 32 位十六進位字元。",
                        "Enter the 32 hexadecimal characters of your api_hash.",
                        "api_hash は 32 桁の 16 進数で入力してください。",
                    ][i]
                );
            }
        }
        Ok(())
    }

    pub fn finish(&self, root: &Path, created: bool, interactive: bool) -> Result<()> {
        let path = root.join("data/config.yml");
        let i = if created {
            self.locale
        } else {
            #[derive(serde::Deserialize)]
            struct Config {
                application_language: Option<String>,
            }
            let config = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_yaml_ng::from_slice::<Config>(&bytes).ok());
            env::var("PGM_LANGUAGE")
                .ok()
                .or_else(|| config.and_then(|c| c.application_language))
                .as_deref()
                .and_then(locale)
                .unwrap_or(2)
        };
        let message = if created {
            [
                "配置已保存",
                "已儲存設定",
                "Configuration saved",
                "設定を保存しました",
            ]
        } else {
            [
                "已保留现有配置",
                "已保留現有設定",
                "Kept existing configuration",
                "既存の設定を保持しました",
            ]
        };
        println!("{} {}", message[i], path.display());
        if interactive
            && tokio::runtime::Runtime::new()?
                .block_on(crate::account::Account::authorize_setup(root))?
        {
            println!(
                "{}",
                [
                    "Telegram 已登录，会话已保存。",
                    "已登入 Telegram，工作階段已儲存。",
                    "Signed in to Telegram. Session saved.",
                    "Telegram にログインしてセッションを保存しました。",
                ][i]
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_validate_hide_secrets_and_preserve_yaml() -> Result<()> {
        let hash = "0123456789abcdef0123456789abcdef";
        let key = r#"a private key with # : "quotes" and \ characters"#;
        let mut answers = [
            ("bad", false),
            ("4", false),
            ("-1", false),
            ("2147483648", false),
            ("42", false),
            ("not-a-hash", true),
            (hash, true),
            ("short", true),
            (key, true),
        ]
        .into_iter();
        let mut ask = |_: &str, hidden| {
            let (value, expected) = answers.next().unwrap();
            assert_eq!(hidden, expected);
            Ok(value.into())
        };
        let wizard = Wizard {
            locale: choose_language(&mut ask)?,
        };
        let config = wizard.build(true, |_| false, ask)?;
        assert!(answers.next().is_none());
        let yaml: serde_yaml_ng::Value = serde_yaml_ng::from_str(&config)?;
        assert_eq!(yaml["application_language"], "ja");
        assert_eq!(yaml["api_id"], "42");
        assert_eq!(yaml["api_hash"], hash);
        assert_eq!(yaml["web_interface"]["secret_key"], key);
        assert_eq!(yaml["web_interface"]["enable"], true);
        assert_eq!(yaml["web_login"], false);
        assert!(yaml["disabled_cmd"].as_sequence().unwrap().is_empty());
        for obsolete in [
            "git_ssh",
            "speed_test_path",
            "allow_analytic",
            "update_check",
            "use_pb",
            "mtp_secret",
        ] {
            assert!(yaml.get(obsolete).is_none(), "{obsolete}");
        }
        assert!(config.contains("# Locale settings"));
        Ok(())
    }

    #[test]
    fn automation_never_prompts_or_persists_environment_secrets() -> Result<()> {
        for (i, code) in LANGUAGES.iter().enumerate() {
            for interactive in [false, true] {
                let config = Wizard { locale: i }.build(
                    interactive,
                    |_| true,
                    |_, _| panic!("unexpected prompt"),
                )?;
                let yaml: serde_yaml_ng::Value = serde_yaml_ng::from_str(&config)?;
                assert_eq!(yaml["application_language"].as_str(), Some(*code));
                assert_eq!(yaml["api_id"], "ID_HERE");
                assert_eq!(yaml["api_hash"], "HASH_HERE");
                assert_eq!(yaml["web_interface"]["enable"], false);
                assert_eq!(yaml["web_interface"]["secret_key"], "RANDOM_STRING_HERE");
            }
        }
        Ok(())
    }

    #[test]
    fn cancelling_setup_does_not_publish_partial_credentials() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let opened = crate::instance::Instance::open_with_initializer(dir.path(), || {
            Wizard::default().build(
                true,
                |_| false,
                |_, hidden| {
                    if hidden {
                        Err(io::ErrorKind::Interrupted.into())
                    } else {
                        Ok("123".into())
                    }
                },
            )
        });
        assert!(opened.is_err());
        assert!(!dir.path().join("data/config.yml").exists());
        Ok(())
    }
}
