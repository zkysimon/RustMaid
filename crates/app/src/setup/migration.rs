//! Copy a stopped local installation. Only the staged copy is ever opened by SQLite.
use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{anyhow, ensure, Context, Result};
use serde_yaml_ng::Value;

use super::{locale, provided, read, Instance, SetupArgs, Wizard, LANGUAGES};

pub(super) struct Source {
    path: PathBuf,
    controller: Option<String>,
}

fn host_helper() -> std::process::Command {
    let mut bash = std::process::Command::new("bash");
    bash.env_remove("BASH_ENV").args([
        "--noprofile",
        "--norc",
        "-c",
        include_str!("../../../../utils/discover-pagermaid.sh"),
        "discover-pagermaid",
    ]);
    bash
}

impl Source {
    fn manual(path: PathBuf) -> Self {
        Self {
            path,
            controller: None,
        }
    }

    fn control(&self, action: &str) -> Result<()> {
        if let Some(controller) = &self.controller {
            let status = host_helper().args([action, controller]).status()?;
            ensure!(
                status.success(),
                "could not {action} PagerMaid ({controller})"
            );
        }
        Ok(())
    }
}

impl Wizard {
    pub(super) fn migration_source(
        &self,
        target: &Path,
        args: &SetupArgs,
    ) -> Result<Option<Source>> {
        if args.migrate_from.is_some() || args.fresh || !args.interactive() {
            return Ok(args.migrate_from.clone().map(Source::manual));
        }
        let choice = [
            "1) 全新安装  2) 从本机 PagerMaid 迁移（自动停止选中的实例）[1]: ",
            "1) 全新安裝  2) 從本機 PagerMaid 遷移（自動停止選取的實例）[1]: ",
            "1) New installation  2) Import local PagerMaid (stops the selected instance) [1]: ",
            "1) 新規インストール  2) この端末の PagerMaid から移行（選択したインスタンスを自動停止）[1]: ",
        ][self.locale];
        loop {
            match read(choice, false)?.as_str() {
                "" | "1" => return Ok(None),
                "2" => break,
                _ => continue,
            }
        }
        if let Some(source) = self.discover(target)? {
            return Ok(Some(source));
        }
        let prompt = [
            "请先停止旧实例，再输入旧实例根目录（包含 data/ 或 config.yml）: ",
            "請先停止舊實例，再輸入原本的根目錄（含 data/ 或 config.yml）: ",
            "Stop the old instance, then enter its root directory (containing data/ or config.yml): ",
            "旧インスタンスを停止し、data/ または config.yml があるルートディレクトリを入力してください: ",
        ][self.locale];
        loop {
            let source = PathBuf::from(read(prompt, false)?);
            if source.is_dir()
                && (source.join("data/config.yml").is_file() || source.join("config.yml").is_file())
            {
                return Ok(Some(Source::manual(source)));
            }
            eprintln!(
                "{}",
                [
                    "找不到旧配置，请检查目录。",
                    "找不到舊設定，請檢查目錄。",
                    "Configuration not found. Check the path.",
                    "設定が見つかりません。パスを確認してください。",
                ][self.locale]
            );
        }
    }

    fn discover(&self, target: &Path) -> Result<Option<Source>> {
        use std::process::Stdio;
        if !cfg!(target_os = "linux") {
            return Ok(None);
        }
        // Embed the same host probe used by the Compose menu. No installation
        // of helper scripts or mounting the Docker socket into a container.
        let output = host_helper()
            .arg("discover")
            .arg(target)
            .arg(LANGUAGES[self.locale])
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output();
        let output = match output {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(output.status.success(), "PagerMaid discovery cancelled");
        let answer = std::str::from_utf8(&output.stdout)?.trim_end_matches(['\r', '\n']);
        if answer.is_empty() {
            return Ok(None);
        }
        let (controller, path) = answer
            .split_once('\t')
            .context("invalid discovery result")?;
        Ok(Some(Source {
            path: path.into(),
            controller: Some(controller.into()),
        }))
    }

    pub(super) fn migrate(
        &mut self,
        path: &Path,
        selected: &Source,
        args: &SetupArgs,
    ) -> Result<Instance> {
        let source = &selected.path;
        // Do not even create the instance lock inside the source. The backup
        // layer independently verifies the final paths and target contents.
        let old = source
            .canonicalize()
            .context("locate the stopped PagerMaid installation")?;
        let target = std::path::absolute(path)?;
        let ancestor = target
            .ancestors()
            .find(|p| p.exists())
            .context("missing installation parent")?
            .canonicalize()?;
        ensure!(
            !ancestor.starts_with(&old) && (!target.exists() || !old.starts_with(&ancestor)),
            "choose a separate empty destination outside the old PagerMaid installation"
        );
        ensure!(
            !provided("STRING_SESSION") && !provided("BOT_TOKEN"),
            "unset STRING_SESSION and BOT_TOKEN before importing a local Telegram account"
        );
        let mut instance = Instance::acquire(path)?;
        let i = self.locale;
        let mut plugins = args.with_plugins;
        if args.interactive() {
            println!("{}", [
                "迁移配置、数据和 Telegram 会话。完成后请勿同时启动新旧实例。",
                "遷移設定、資料和 Telegram 工作階段。完成後請勿同時啟動新舊實例。",
                "Importing settings, data and Telegram sessions. Never run both copies together.",
                "設定、データ、Telegram セッションを移行します。同じセッションを同時に使用しないでください。",
            ][i]);
            if !plugins && source.join("plugins").is_dir() {
                let prompt = [
                    "同时迁移受信任的插件？启用的插件将以你的账号权限运行 [y/N]: ",
                    "同時遷移信任的外掛？啟用的外掛將以你的帳號權限執行 [y/N]: ",
                    "Include trusted plugins? Enabled plugins will run with your account permissions [y/N]: ",
                    "信頼できるプラグインも移行しますか？有効なものはアカウント権限で実行されます [y/N]: ",
                ][i];
                plugins = matches!(
                    read(prompt, false)?.to_ascii_lowercase().as_str(),
                    "y" | "yes"
                );
            }
        }
        selected.control("stop")?;
        let result =
            pagermaid_backup::import_pagermaid(&instance.root, source, plugins, |staging| {
                // An immediate `run` discovers plugins even if none were imported.
                fs::create_dir_all(staging.join("plugins"))?;
                let data = staging.join("data");
                self.prepare_config(&data.join("config.yml"), args)?;
                let native = data.join("pagermaid-rust.session");
                if !native.try_exists()? {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(pagermaid_telegram::import_legacy_sessions(&data, &native))
                        .context(
                            "check the old Telegram sessions; select one consistent account",
                        )?;
                }
                Ok(())
            });
        if let Err(error) = result {
            if let Err(restart) = selected.control("start") {
                return Err(error.context(format!("PagerMaid import failed; {restart}")));
            }
            return Err(error.context("PagerMaid import failed"));
        }
        instance.created_config = true;
        println!(
            "{}",
            [
                "迁移完成，原目录未改动。",
                "遷移完成，原目錄未變更。",
                "Import complete. The original directory is unchanged.",
                "移行しました。元のディレクトリは変更されていません。",
            ][self.locale]
        );
        Ok(instance)
    }

    fn prepare_config(&mut self, path: &Path, args: &SetupArgs) -> Result<()> {
        // Never surface a YAML parser diagnostic containing credential text.
        let bytes = fs::read(path)?;
        let mut config: serde_yaml_ng::Mapping = serde_yaml_ng::from_slice(&bytes)
            .map_err(|_| anyhow!("invalid PagerMaid config.yml"))?;
        ensure!(
            !config.is_empty() && config.keys().all(Value::is_string),
            "expected PagerMaid settings in config.yml"
        );
        let mut changed = false;
        if args.interactive() || args.language.is_some() {
            let code = LANGUAGES[self.locale];
            if config.get("application_language").and_then(Value::as_str) != Some(code) {
                config.insert("application_language".into(), code.into());
                changed = true;
            }
        } else {
            self.locale = config
                .get("application_language")
                .and_then(Value::as_str)
                .and_then(locale)
                .unwrap_or(2);
        }
        if args.interactive() {
            let has_id = config.get("api_id").is_some_and(|v| {
                v.as_i64()
                    .or_else(|| v.as_str()?.parse().ok())
                    .is_some_and(|id| (1..=i64::from(i32::MAX)).contains(&id))
            });
            let has_hash = config
                .get("api_hash")
                .and_then(Value::as_str)
                .is_some_and(|v| !v.trim().is_empty() && v != "HASH_HERE");
            self.credentials(
                |name| provided(name) || if name == "API_ID" { has_id } else { has_hash },
                read,
                |key, _, value| {
                    config.insert(key.into(), value.into());
                    changed = true;
                    Ok(())
                },
            )?;
        }
        // A legacy placeholder must never become a public management password.
        let web = config.get("web_interface").and_then(Value::as_mapping);
        let key = web
            .and_then(|section| section.get("secret_key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if args.interactive()
            && !provided("WEB_SECRET_KEY")
            && (key.is_empty()
                || key.eq_ignore_ascii_case("secret_key")
                || key.eq_ignore_ascii_case("random_string_here"))
        {
            let mut section = web.cloned().unwrap_or_default();
            if let Some(key) = self.web_key(read)? {
                section.insert("enable".into(), "True".into());
                section.insert("secret_key".into(), key.into());
            } else {
                section.insert("enable".into(), "False".into());
                config.insert("web_login".into(), "False".into());
            }
            config.insert("web_interface".into(), Value::Mapping(section));
            changed = true;
        }
        if changed {
            let document = serde_yaml_ng::to_string(&config)
                .map_err(|_| anyhow!("cannot encode migrated settings"))?;
            fs::write(path, document)?;
        }
        Ok(())
    }
}
