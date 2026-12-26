use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_tl_types::{enums as e, functions as f, types as t, Deserializable, Serializable};
use std::path::PathBuf;

#[path = "../../../../tests/support/backup.rs"]
mod fixture;

const MODIFY: &[u8] = b"from telethon import events\nfrom pagermaid.listener import listener\n@listener(command='private_modify')\nasync def manage(context):\n    pass\n";
const PYRO: &[u8] = b"from pyrogram import filters\nfrom pagermaid.listener import listener\n@listener(command='private_pyro')\nasync def manage(message):\n    pass\n";
const BROKEN: &[u8] =
    b"from telethon import events\nraise RuntimeError('fixture private import failure')\n";
const UNKNOWN: &[u8] = b"from pagermaid.listener import listener\n@listener(command='private_unknown')\nasync def manage(msg):\n    pass\n";

struct DocumentHost {
    filename: String,
    bytes: Vec<u8>,
    group: bool,
    slow_download: bool,
    actions: Mutex<Vec<Action>>,
}

impl DocumentHost {
    fn new(filename: &str, bytes: &[u8], group: bool) -> Self {
        Self {
            filename: filename.to_owned(),
            bytes: bytes.to_vec(),
            group,
            slow_download: false,
            actions: Mutex::new(Vec::new()),
        }
    }

    async fn delay_download(&self, action: &Action) {
        if self.slow_download
            && action.op == "raw"
            && action.extra["tl"]
                .as_str()
                .and_then(|s| STANDARD.decode(s).ok())
                .is_some_and(|bytes| f::upload::GetFile::from_boxed_bytes(&bytes).is_ok())
        {
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        }
    }

    fn response(&self, action: Action) -> Result<Value> {
        if action.op == "edit" {
            self.actions.lock().unwrap().push(action);
            return Ok(Value::Null);
        }
        assert_eq!(action.op, "raw");
        let bytes = STANDARD.decode(action.extra["tl"].as_str().unwrap())?;
        if let Ok(request) = f::messages::GetMessages::from_boxed_bytes(&bytes) {
            assert_eq!(request.id, vec![t::InputMessageId { id: 10 }.into()]);
            let (_, mut message) = fixture::packet(10, "", None);
            message.media = Some(
                t::MessageMediaDocument {
                    nopremium: false,
                    spoiler: false,
                    video: false,
                    round: false,
                    voice: false,
                    document: Some(
                        t::Document {
                            id: 71,
                            access_hash: 72,
                            file_reference: vec![73],
                            date: 0,
                            mime_type: "text/x-python".to_owned(),
                            size: self.bytes.len() as i64,
                            thumbs: None,
                            video_thumbs: None,
                            dc_id: 3,
                            attributes: vec![t::DocumentAttributeFilename {
                                file_name: self.filename.clone(),
                            }
                            .into()],
                        }
                        .into(),
                    ),
                    alt_documents: None,
                    video_cover: None,
                    video_timestamp: None,
                    ttl_seconds: None,
                }
                .into(),
            );
            if self.group {
                message.peer_id = t::PeerChat { chat_id: 7 }.into();
                let page = e::messages::Messages::from(t::messages::Messages {
                    messages: vec![message.into()],
                    topics: vec![],
                    chats: vec![t::Chat {
                        creator: false,
                        left: false,
                        deactivated: false,
                        call_active: false,
                        call_not_empty: false,
                        noforwards: false,
                        id: 7,
                        title: "Fixture".to_owned(),
                        photo: e::ChatPhoto::Empty,
                        participants_count: 2,
                        date: 0,
                        version: 1,
                        migrated_to: None,
                        admin_rights: None,
                        default_banned_rights: None,
                    }
                    .into()],
                    users: vec![],
                });
                return Ok(json!({"tl":STANDARD.encode(page.to_bytes())}));
            }
            return Ok(fixture::read(message)["value"].clone());
        }
        if let Ok(request) = f::users::GetFullUser::from_boxed_bytes(&bytes) {
            assert!(!self.group);
            assert_eq!(request.id, e::InputUser::UserSelf);
            let mut body = vec![0; 8];
            body.extend(42i64.to_le_bytes());
            let settings: e::PeerSettings = t::PeerSettings::from_bytes(&[0; 4])?.into();
            body.extend(settings.to_bytes());
            let notifications: e::PeerNotifySettings =
                t::PeerNotifySettings::from_bytes(&[0; 4])?.into();
            body.extend(notifications.to_bytes());
            body.extend(0i32.to_le_bytes());
            let profile = e::users::UserFull::from(t::users::UserFull {
                full_user: t::UserFull::from_bytes(&body)?.into(),
                chats: vec![],
                users: vec![],
            });
            return Ok(json!({"tl":STANDARD.encode(profile.to_bytes())}));
        }
        let request = f::upload::GetFile::from_boxed_bytes(&bytes)?;
        let e::InputFileLocation::InputDocumentFileLocation(location) = request.location else {
            bail!("unexpected file location");
        };
        assert_eq!((location.id, request.offset), (71, 0));
        assert_eq!(action.extra["dc_id"], 3);
        let file = e::upload::File::from(t::upload::File {
            r#type: e::storage::FileType::FileUnknown,
            mtime: 0,
            bytes: self.bytes.clone(),
        });
        Ok(json!({"tl":STANDARD.encode(file.to_bytes())}))
    }
}

#[async_trait]
impl Transport for DocumentHost {
    async fn invoke(&self, action: Action) -> Result<Value> {
        assert!(
            self.group || (action.op == "edit" && action.chat_id == -7),
            "Saved Messages must use an account-bound transport"
        );
        self.delay_download(&action).await;
        self.response(action)
    }

    async fn invoke_as_owner(&self, owner: i64, action: Action) -> Result<Value> {
        assert_eq!(owner, 42);
        assert!(!self.group);
        self.delay_download(&action).await;
        self.response(action)
    }
}

fn command_event(id: i32, group: bool) -> Event {
    let (mut event, mut original) = fixture::packet(id, "-apt install", Some(10));
    if group {
        event.chat_id = -7;
        original.peer_id = t::PeerChat { chat_id: 7 }.into();
        original.from_id = Some(t::PeerUser { user_id: 42 }.into());
        let update: e::Update = t::UpdateNewMessage {
            message: original.into(),
            pts: 1,
            pts_count: 1,
        }
        .into();
        event.raw.as_mut().unwrap()["tl"] = STANDARD.encode(update.to_bytes()).into();
    }
    event
}

// A genuine SDK startup may cross the one-second threshold on slower
// runners. Only the exact, localized progress for this command is optional.
fn final_edit<'a>(actions: &'a [Action], event: &Event, progress: &str) -> Result<&'a str> {
    let final_action = match actions {
        [final_action] => final_action,
        [notice, final_action] if notice.text == progress => final_action,
        _ => bail!("expected one final edit and at most one matching progress edit: {actions:?}"),
    };
    ensure!(
        !final_action.text.is_empty() && final_action.text != progress,
        "progress without a final result: {actions:?}"
    );
    for action in actions {
        ensure!(
            action.op == "edit"
                && action.chat_id == event.chat_id
                && action.message_id == Some(event.id)
                && action.extra["topic_id"].as_i64() == event.topic_id,
            "edit escaped the original command scope: {action:?}"
        );
        for forbidden in [
            "private_payload",
            "missing-worker",
            "fixture private import failure",
            "SHA-256",
            "packages/",
        ] {
            ensure!(
                !action.text.contains(forbidden),
                "private text in response: {action:?}"
            );
        }
    }
    Ok(&final_action.text)
}

#[test]
fn edit_fixture_requires_one_scoped_final_and_only_matching_optional_notice() -> Result<()> {
    let e = event("-apt install catalog_modify");
    let progress = "Installing plugins…";
    let notice = e.response(progress);
    let result = e.response("Installed: catalog_modify");
    assert_eq!(final_edit(&[result.clone()], &e, progress)?, result.text);
    assert_eq!(
        final_edit(&[notice.clone(), result.clone()], &e, progress)?,
        result.text
    );
    for incorrect in [
        vec![],
        vec![notice.clone()],
        vec![notice.clone(), notice.clone(), result.clone()],
        vec![result.clone(), notice.clone()],
        vec![result.clone(), result.clone()],
        vec![e.response("Updating plugins…"), result.clone()],
        vec![e.response("private_payload"), result.clone()],
    ] {
        assert!(
            final_edit(&incorrect, &e, progress).is_err(),
            "{incorrect:?}"
        );
    }
    for change in ["peer", "topic", "message", "kind"] {
        let mut wrong = notice.clone();
        match change {
            "peer" => wrong.chat_id -= 1,
            "topic" => wrong.extra["topic_id"] = json!(99),
            "message" => wrong.message_id = Some(99),
            _ => wrong.op = "send".into(),
        }
        assert!(final_edit(&[wrong, result.clone()], &e, progress).is_err());
    }
    Ok(())
}

#[test]
fn private_transport_requires_an_original_direct_new_saved_message() {
    let (mut event, mut original) = fixture::packet(13, "-apt install", Some(10));
    assert_eq!(saved_attachment_owner(&event), Some(42));
    original.from_id = Some(t::PeerUser { user_id: 17 }.into());
    let update: e::Update = t::UpdateNewMessage {
        message: original.into(),
        pts: 1,
        pts_count: 1,
    }
    .into();
    event.raw.as_mut().unwrap()["tl"] = STANDARD.encode(update.to_bytes()).into();
    assert_eq!(saved_attachment_owner(&event), None);
    let mut edited = command_event(13, false);
    edited.kind = "edited".to_owned();
    assert_eq!(saved_attachment_owner(&edited), None);
    assert_eq!(saved_attachment_owner(&command_event(13, true)), None);
}

#[test]
fn only_original_owner_replies_can_introduce_a_manual_plugin() -> Result<()> {
    let rpc = Mock::default();
    let host = crate::user_commands::Managed(&rpc);
    let allowed = |event: &Event| pagermaid_user_commands::original_package_reply(event, &host);
    for group in [true, false] {
        let mut event = command_event(13, group);
        assert!(allowed(&event)?);
        event.sender_id = 77;
        assert!(!allowed(&event)?);
        event.sender_id = 42;
        event.kind = "edited".to_owned();
        assert!(!allowed(&event)?);
    }
    let (mut event, _) = fixture::packet(13, "-apt install", None);
    event.raw.as_mut().unwrap()["reply_to_message_id"] = json!(10);
    assert!(!allowed(&event)?);
    let mut event = command_event(13, false);
    event.text = "-apt install other".to_owned();
    assert!(!allowed(&event)?);
    Ok(())
}

async fn setup() -> Result<(tempfile::TempDir, String, tokio::task::JoinHandle<()>)> {
    let dir = tempfile::tempdir()?;
    let (base, server) = serve(|path| {
        path.ends_with("/list.json")
            .then(|| br#"{"list":[]}"#.to_vec())
    })
    .await?;
    fs::create_dir(dir.path().join("data"))?;
    fs::write(dir.path().join("data/config.yml"), format!(
        "git_source: '{base}/pyro/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"
    ))?;
    Ok((dir, base, server))
}

#[tokio::test]
async fn owner_reply_installs_the_original_file_without_a_local_source() -> Result<()> {
    for (group, bytes, expected) in [
        (false, MODIFY, Dialect::Modify),
        (true, PYRO, Dialect::Pyro),
        (true, UNKNOWN, Dialect::Pyro),
        (false, &b"import subprocess, pickle\n"[..], Dialect::Pyro),
    ] {
        let (dir, _base, server) = setup().await?;
        let rpc = Arc::new(DocumentHost::new("private.py", bytes, group));
        let runtime = Runtime::open(Instance::open(dir.path())?, None, rpc)?;
        let event = command_event(13, group);
        let apt = Apt {
            runtime: &runtime,
            catalog: Catalog::new(dir.path())?,
            lang: Language::default(),
            event: &event,
            prefix: "-",
            spelling: "apt",
        };
        let reply = apt.install_document().await?;
        assert!(reply.as_str().contains("Installed"));
        assert!(!dir.path().join("packages").exists());
        assert!(!dir.path().join("data/plugin_dialects.json").exists());
        let (plugin, installed) = apt.catalog.installed_file("private").await?;
        assert_eq!(installed, bytes);
        assert_eq!(plugin.dialect, Some(expected));
        assert!(plugin.status && plugin.origin.unwrap().url.is_none());
        assert!(pagermaid_catalog::local_versions(dir.path())?.is_empty());
        apt.install_snapshot("private.py", b"pass\n".to_vec())
            .await?;
        assert_eq!(fs::read(dir.path().join("plugins/private.py"))?, b"pass\n");
        apt.change_local("private", "apt.remove").await?;
        assert!(!dir.path().join("plugins/private.py").exists());
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn reply_replaces_a_disabled_distribution_without_touching_the_original() -> Result<()> {
    let (dir, _base, server) = setup().await?;
    let root = dir.path();
    let rpc = Arc::new(DocumentHost::new("private.py", PYRO, true));
    let runtime = Runtime::open(Instance::open(root)?, None, rpc)?;
    let event = command_event(13, true);
    let apt = Apt {
        runtime: &runtime,
        catalog: Catalog::new(root)?,
        lang: Language::default(),
        event: &event,
        prefix: "-",
        spelling: "apt",
    };
    let source = root.join("packages/private.py");
    fs::create_dir(root.join("packages"))?;
    fs::write(&source, MODIFY)?;
    let offer = local_apt::lookup(root, "private")?.unwrap();
    local_apt::stage(root, &offer, false)?.accept();
    apt.change_local("private", "apt.disable").await?;
    assert!(local_apt::managed_names(root)?.contains("private"));
    apt.install_document().await?;
    assert_eq!(fs::read(&source)?, MODIFY);
    assert_eq!(fs::read(root.join("plugins/private.py.disabled"))?, PYRO);
    assert!(!root.join("plugins/private.py").exists());
    assert!(!local_apt::managed_names(root)?.contains("private"));
    let (plugin, _) = apt.catalog.installed_file("private").await?;
    assert!(!plugin.status && !plugin.installed);
    assert_eq!(plugin.dialect, Some(Dialect::Pyro));
    assert!(available::update_candidates(root, &apt.catalog)
        .await?
        .is_empty());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn failed_reply_replacement_restores_the_local_file_and_receipt() -> Result<()> {
    let (dir, _base, server) = setup().await?;
    let root = dir.path();
    let rpc = Arc::new(DocumentHost::new("private.py", BROKEN, false));
    let worker = root.join("missing-worker");
    let runtime = Runtime::open(Instance::open(root)?, Some(&worker), rpc.clone())?;
    runtime.start_plugins().await?;
    let source = root.join("private.py");
    fs::write(&source, MODIFY)?;
    let offer = local_apt::Offer::from_path(&source)?;
    local_apt::stage(root, &offer, false)?.accept();
    fs::remove_file(source)?;
    let event = command_event(13, false);
    let language = runtime.builtins.services().language()?;
    runtime.dispatch(event.clone()).await?;
    assert_eq!(
        final_edit(
            &rpc.actions.lock().unwrap(),
            &event,
            language.text("progress_apt_install", "Installing plugins…")
        )?,
        failure_notice("apt.install", &language)
    );
    assert_eq!(fs::read(root.join("plugins/private.py"))?, MODIFY);
    assert_eq!(
        local_apt::installed_version(root, "private")?,
        Some(offer.version)
    );
    assert!(!root.join("data/plugin_catalog_sources.json").exists());
    assert!(!root.join("data/plugin_dialects.json").exists());
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn attachment_dispatch_delegates_loading_and_rolls_back_failed_activation() -> Result<()> {
    let (dir, _base, server) = setup().await?;
    let missing = dir.path().join("missing-worker");
    for (group, bytes) in [
        (false, &b"import subprocess\n"[..]),
        (true, b"import pickle\n"),
        (true, b"def invalid(:"),
        (false, BROKEN),
        (true, MODIFY),
    ] {
        let rpc = Arc::new(DocumentHost::new("private.py", bytes, group));
        let runtime = Runtime::open(Instance::open(dir.path())?, Some(&missing), rpc.clone())?;
        runtime.start_plugins().await?;
        let mut non_owner = command_event(12, group);
        non_owner.sender_id = 77;
        non_owner.outgoing = false;
        runtime.dispatch(non_owner).await?;
        assert!(rpc.actions.lock().unwrap().is_empty());
        let event = command_event(13, group);
        let language = runtime.builtins.services().language()?;
        runtime.dispatch(event.clone()).await?;
        {
            let actions = rpc.actions.lock().unwrap();
            let reply = final_edit(
                &actions,
                &event,
                language.text("progress_apt_install", "Installing plugins…"),
            )?;
            assert_eq!(reply, failure_notice("apt.install", &language));
        }
        assert!(runtime.issues().await.is_empty());
        assert!(!dir.path().join("plugins/private.py").exists());
        assert!(!dir.path().join("data/plugin_catalog_sources.json").exists());
        assert!(!dir.path().join("data/plugin_dialects.json").exists());
        assert!(!dir.path().join("packages").exists());
        assert!(pagermaid_catalog::local_versions(dir.path())?.is_empty());
        runtime.close_plugins().await?;
    }
    server.abort();
    Ok(())
}

#[tokio::test]
async fn telegram_rejects_backend_prefix_for_a_single_selector() -> Result<()> {
    let (dir, _base, server) = setup().await?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(Instance::open(dir.path())?, None, rpc.clone())?;
    runtime.start_plugins().await?;
    let language = runtime.builtins.services().language()?;
    for (id, prefix) in [(13, "modify"), (14, "pyro")] {
        let mut request = event(&format!("-apt install {prefix}:plugin"));
        request.id = id;
        runtime.dispatch(request.clone()).await?;
        let actions = std::mem::take(&mut *rpc.0.lock().unwrap());
        let reply = final_edit(
            &actions,
            &request,
            language.text("progress_apt_install", "Installing plugins…"),
        )?;
        assert!(reply.contains("-apt install <name>"));
        assert!(!reply.contains("modify:") && !reply.contains("pyro:"));
    }
    assert!(pagermaid_catalog::local_versions(dir.path())?.is_empty());
    assert_eq!(fs::read_dir(dir.path().join("plugins"))?.count(), 0);
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
#[ignore = "requires a real pagermaid-legacy-host and its pinned Python SDK environment"]
async fn reply_install_preserves_document_identity_both_legacy_sdks_and_activation_rollback(
) -> Result<()> {
    let worker = PathBuf::from(
        std::env::var_os("PAGERMAID_TEST_LEGACY_HOST").context("select a built legacy host")?,
    );
    for (bytes, local_bytes, name, expected_sdk, group) in [
        (MODIFY, None, "private_modify", Some("modify"), false),
        (PYRO, None, "private_pyro", Some("pyro"), true),
        (BROKEN, None, "broken", None, false),
        (
            MODIFY,
            Some(MODIFY),
            "private_modify",
            Some("modify"),
            false,
        ),
        (PYRO, Some(PYRO), "private_pyro", Some("pyro"), false),
        (MODIFY, Some(PYRO), "private_modify", Some("modify"), false),
        (BROKEN, Some(BROKEN), "broken", None, false),
    ] {
        let (dir, _base, server) = setup().await?;
        let filename = format!("{name}.py");
        let local = dir.path().join("packages").join(&filename);
        if let Some(source) = local_bytes {
            fs::create_dir_all(local.parent().unwrap())?;
            fs::write(&local, source)?;
        }
        let rpc = Arc::new(DocumentHost::new(&filename, bytes, group));
        let runtime = Runtime::open(Instance::open(dir.path())?, Some(&worker), rpc.clone())?;
        runtime.start_plugins().await?;
        let event = command_event(13, group);
        let language = runtime.builtins.services().language()?;
        runtime.dispatch(event.clone()).await?;
        let actions = rpc.actions.lock().unwrap().clone();
        let reply = final_edit(
            &actions,
            &event,
            language.text("progress_apt_install", "Installing plugins…"),
        )?;
        let extension = dir.path().join("plugins").join(&filename);
        if let Some(dialect) = expected_sdk {
            assert_eq!(fs::read(&extension)?, bytes);
            let registered = runtime.registered().await;
            assert!(registered
                .iter()
                .any(|r| r["plugin"] == name && r["dialect"] == dialect));
            assert!(
                reply.contains(&format!(
                    "{}: {name}",
                    language.text("apt_install_success", "Installed")
                )),
                "{reply}"
            );
        } else {
            assert!(!extension.exists());
            assert!(!local_apt::managed_names(dir.path())?.contains(name));
            assert_eq!(reply, failure_notice("apt.install", &language));
        }
        assert_eq!(fs::read(&local).ok().as_deref(), local_bytes);
        assert!(runtime.issues().await.is_empty());
        runtime.close_plugins().await?;
        server.abort();
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires a real pagermaid-legacy-host and its pinned Python SDK environment"]
async fn catalog_backend_follows_verified_python_not_source_label_in_every_install_path(
) -> Result<()> {
    use std::sync::atomic::{AtomicU8, Ordering};
    let worker = PathBuf::from(
        std::env::var_os("PAGERMAID_TEST_LEGACY_HOST").context("select a built legacy host")?,
    );
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let revision = Arc::new(AtomicU8::new(1));
    let serving = revision.clone();
    let (base, server) = serve(move |path| {
        let current = serving.load(Ordering::SeqCst);
        let row = |name, version| {
            json!({
                "name":name,"version":version,"des_short":"fixture","supported":true,
                "section":"fixture","maintainer":"owner","size":"tiny"
            })
        };
        Some(match path {
            "/pyro/list.json" => {
                serde_json::to_vec(&json!({"list":[row("catalog_modify", current)]})).unwrap()
            }
            "/modify/list.json" => serde_json::to_vec(
                &json!({"list":[row("catalog_pyro", 1), row("catalog_modify", 99)]}),
            )
            .unwrap(),
            "/pyro/catalog_modify/main.py" if current == 1 => MODIFY.to_vec(),
            "/pyro/catalog_modify/main.py" if current == 2 => {
                [MODIFY, b"# revision two\n"].concat()
            }
            "/pyro/catalog_modify/main.py" => BROKEN.to_vec(),
            "/modify/catalog_pyro/main.py" => PYRO.to_vec(),
            "/modify/catalog_modify/main.py" => b"# not the installed origin\n".to_vec(),
            _ => return None,
        })
    })
    .await?;
    let instance = Instance::open(root)?;
    fs::write(root.join("data/config.yml"), format!(
        "git_source: '{base}/pyro/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"
    ))?;
    let rpc = Arc::new(DocumentHost::new("catalog_modify.py", UNKNOWN, false));
    let runtime = Runtime::open(instance, Some(&worker), rpc.clone())?;
    runtime.start_plugins().await?;
    let issue_free = || async {
        assert!(runtime.issues().await.is_empty());
    };
    let name_command = |id, text: &str| Event { id, ..event(text) };
    let language = runtime.builtins.services().language()?;
    let install_progress = language.text("progress_apt_install", "Installing plugins…");
    let update_progress = language.text("progress_apt_update", "Updating plugins…");
    for (id, name) in [(11, "catalog_modify"), (12, "catalog_pyro")] {
        let command = name_command(id, &format!("-apt install {name}"));
        runtime.dispatch(command.clone()).await?;
        let actions = std::mem::take(&mut *rpc.actions.lock().unwrap());
        let reply = final_edit(&actions, &command, install_progress)?;
        assert!(
            reply.contains(&format!(
                "{}: {name}",
                language.text("apt_install_success", "Installed")
            )),
            "{reply}"
        );
    }
    issue_free().await;
    assert!(!root.join("packages").exists());

    let catalog = Catalog::new(root)?;
    let registered = runtime.registered().await;
    for (name, source, effective, expected_bytes) in [
        ("catalog_modify", Dialect::Pyro, "modify", MODIFY),
        ("catalog_pyro", Dialect::Modify, "pyro", PYRO),
    ] {
        let (plugin, bytes) = catalog.installed_file(name).await?;
        assert_eq!(bytes, expected_bytes);
        assert_eq!(plugin.origin.unwrap().dialect, source);
        assert_eq!(plugin.dialect.unwrap().as_str(), effective);
        assert!(registered
            .iter()
            .any(|r| r["plugin"] == name && r["dialect"] == effective));
    }
    revision.store(2, Ordering::SeqCst);
    let update = name_command(14, "-apt update catalog_modify");
    runtime.dispatch(update.clone()).await?;
    {
        let actions = std::mem::take(&mut *rpc.actions.lock().unwrap());
        let reply = final_edit(&actions, &update, update_progress)?;
        assert!(
            reply.contains(&format!(
                "{}: catalog_modify",
                language.text("apt_updated", "Updated")
            )),
            "{reply}"
        );
    }
    let (installed, original_bytes) = catalog.installed_file("catalog_modify").await?;
    assert_eq!(
        installed.origin.as_ref().unwrap().url.as_deref(),
        Some(format!("{base}/pyro/").as_str())
    );
    assert_eq!(installed.version, Some(2.0));
    assert!(original_bytes.ends_with(b"# revision two\n"));
    let origin_manifest = fs::read(root.join("data/plugin_catalog_sources.json"))?;
    let backend_manifest = fs::read(root.join("data/plugin_dialects.json"))?;
    let local_versions = fs::read(root.join("plugins/version.json"))?;
    revision.store(3, Ordering::SeqCst);
    let update = name_command(15, "-apt update catalog_modify");
    runtime.dispatch(update.clone()).await?;
    {
        let actions = std::mem::take(&mut *rpc.actions.lock().unwrap());
        let reply = final_edit(&actions, &update, update_progress)?;
        assert_eq!(
            reply,
            language.text("apt_update_rollback", "Plugin update rolled back after a load error. Previous plugin files were restored.")
        );
    }
    let (rolled_back, rolled_back_bytes) = catalog.installed_file("catalog_modify").await?;
    assert_eq!(rolled_back, installed);
    assert_eq!(rolled_back_bytes, original_bytes);
    for (path, before) in [
        ("data/plugin_catalog_sources.json", origin_manifest),
        ("data/plugin_dialects.json", backend_manifest),
        ("plugins/version.json", local_versions),
    ] {
        assert_eq!(fs::read(root.join(path))?, before);
    }
    issue_free().await;
    let attachment = command_event(16, false);
    runtime.dispatch(attachment.clone()).await?;
    {
        let actions = std::mem::take(&mut *rpc.actions.lock().unwrap());
        let reply = final_edit(
            &actions,
            &attachment,
            language.text("progress_apt_install", "Installing plugins…"),
        )?;
        assert!(
            reply.contains(&format!(
                "{}: catalog_modify",
                language.text("apt_install_success", "Installed")
            )),
            "{reply}"
        );
    }
    issue_free().await;
    let (replacement, contents) = catalog.installed_file("catalog_modify").await?;
    assert_eq!(contents, UNKNOWN);
    assert!(!replacement.installed && replacement.origin.unwrap().url.is_none());
    assert_eq!(replacement.dialect, Some(Dialect::Pyro));
    assert!(runtime
        .registered()
        .await
        .iter()
        .any(|r| { r["plugin"] == "catalog_modify" && r["dialect"] == "pyro" }));
    assert!(catalog.installed_file("catalog_pyro").await?.0.installed);
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
#[ignore = "requires a real pagermaid-legacy-host and its pinned Python SDK environment"]
async fn routed_owner_reply_installs_in_the_existing_legacy_worker() -> Result<()> {
    let worker = PathBuf::from(
        std::env::var_os("PAGERMAID_TEST_LEGACY_HOST").context("select a built legacy host")?,
    );
    let (dir, _base, server) = setup().await?;
    let instance = Instance::open(dir.path())?;
    fs::write(
        dir.path().join("data/plugin_dialects.json"),
        r#"{"keep":"pyro"}"#,
    )?;
    fs::write(dir.path().join("plugins/keep.py"),
        "from pagermaid.listener import listener\n@listener(command='keep')\nasync def command(message): pass\n")?;
    fs::write(dir.path().join("plugins/already_broken.py"), BROKEN)?;
    let with_import = b"import subprocess, pickle\nfrom pagermaid.listener import listener\n@listener(command='private_unknown')\nasync def manage(msg): pass\n";
    let rpc = Arc::new(DocumentHost::new("private_unknown.py", with_import, false));
    let runtime = Runtime::open(instance, Some(&worker), rpc.clone())?;
    runtime.start_plugins().await?;
    runtime.dispatch(super::event("-keep")).await?;
    let before = runtime.generation().await?;
    let event = command_event(13, false);
    runtime.dispatch(event.clone()).await?;
    let after = runtime.generation().await?;
    assert!(before.extensions.shares_worker(&after.extensions));
    assert_eq!(after.issues.len(), 1);
    assert_eq!(after.issues[0]["plugin"], "already_broken");
    assert!(after
        .registrations
        .iter()
        .any(|r| r["plugin"] == "private_unknown" && r["dialect"] == "pyro"));
    assert_eq!(
        fs::read(dir.path().join("plugins/private_unknown.py"))?,
        with_import
    );
    let language = runtime.builtins.services().language()?;
    let actions = rpc.actions.lock().unwrap().clone();
    let reply = final_edit(
        &actions,
        &event,
        language.text("progress_apt_install", "Installing plugins…"),
    )?;
    assert!(
        reply.contains(&format!(
            "{}: private_unknown",
            language.text("apt_install_success", "Installed")
        )),
        "{reply}"
    );
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn routed_slow_saved_reply_shows_progress_once_then_the_import_error() -> Result<()> {
    let (dir, _base, server) = setup().await?;
    let mut host = DocumentHost::new("private.py", b"exec(private_payload)\n", false);
    host.slow_download = true;
    let rpc = Arc::new(host);
    let runtime = Runtime::open(Instance::open(dir.path())?, None, rpc.clone())?;
    runtime.start_plugins().await?;
    let language = runtime.builtins.services().language()?;
    runtime.dispatch(command_event(13, false)).await?;
    let actions = rpc.actions.lock().unwrap().clone();
    let [checking, rejected] = actions.as_slice() else {
        bail!("expected one progress edit and one final edit")
    };
    assert_eq!(
        checking.text,
        language.text("progress_apt_install", "Installing plugins…")
    );
    assert_eq!(rejected.text, failure_notice("apt.install", &language));
    for action in actions {
        assert_eq!(
            (action.op.as_str(), action.chat_id, action.message_id),
            ("edit", 42, Some(13))
        );
        assert!(!action.text.contains("private_payload"));
    }
    assert!(!dir.path().join("plugins/private.py").exists());
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}
