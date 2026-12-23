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
    actions: Mutex<Vec<Action>>,
}

impl DocumentHost {
    fn new(filename: &str, bytes: &[u8], group: bool) -> Self {
        Self {
            filename: filename.to_owned(),
            bytes: bytes.to_vec(),
            group,
            actions: Mutex::new(Vec::new()),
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
        self.response(action)
    }

    async fn invoke_as_owner(&self, owner: i64, action: Action) -> Result<Value> {
        assert_eq!(owner, 42);
        assert!(!self.group);
        self.response(action)
    }
}

fn command_event(id: i32, group: bool) -> Event {
    let (mut event, mut original) = fixture::packet(id, "-apt install", Some(10));
    if group {
        event.chat_id = -7;
        original.peer_id = t::PeerChat { chat_id: 7 }.into();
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

#[test]
fn private_preview_requires_an_original_direct_new_saved_message() {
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
async fn unapproved_attachment_dispatch_previews_only_in_saved_messages_and_never_installs(
) -> Result<()> {
    let (dir, _base, server) = setup().await?;
    for (group, bytes, expect_preview) in [
        (false, MODIFY, true),
        (false, PYRO, true),
        (false, UNKNOWN, true),
        (false, BROKEN, true),
        (true, MODIFY, false),
    ] {
        let rpc = Arc::new(DocumentHost::new("private.py", bytes, group));
        let runtime = Runtime::open(Instance::open(dir.path())?, None, rpc.clone())?;
        runtime.start_plugins().await?;
        let mut non_owner = command_event(12, group);
        non_owner.sender_id = 77;
        non_owner.outgoing = false;
        runtime.dispatch(non_owner).await?;
        assert!(rpc.actions.lock().unwrap().is_empty());
        runtime.dispatch(command_event(13, group)).await?;
        {
            let actions = rpc.actions.lock().unwrap();
            let [reply] = actions.as_slice() else {
                bail!("expected one response")
            };
            if expect_preview {
                assert!(reply.text.contains(&format!("{:x}", Sha256::digest(bytes))));
                assert!(reply.text.contains("packages/") && reply.text.contains("-apt install"));
            } else {
                assert!(reply.text.contains("Saved Messages") && !reply.text.contains("SHA-256"));
                assert!(!reply.text.contains("Modify") && !reply.text.contains("private.py"));
            }
            assert!(!reply.text.contains("fixture private import failure"));
            assert!(!reply.text.contains("Modify") && !reply.text.contains("Pyro"));
        }
        assert!(runtime.issues().await.is_empty());
        assert!(!dir.path().join("plugins/private.py").exists());
        assert!(!dir.path().join("packages").exists());
        assert!(pagermaid_catalog::local_versions(dir.path())?.is_empty());
        runtime.close_plugins().await?;
    }
    server.abort();
    Ok(())
}

#[tokio::test]
async fn telegram_rejects_an_install_with_a_backend_prefix_before_changing_the_batch() -> Result<()>
{
    let (dir, _base, server) = setup().await?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(Instance::open(dir.path())?, None, rpc.clone())?;
    runtime.start_plugins().await?;
    for (id, prefix) in [(13, "modify"), (14, "pyro")] {
        let mut request = event(&format!("-apt install {prefix}:plugin other"));
        request.id = id;
        runtime.dispatch(request).await?;
    }
    assert!(pagermaid_catalog::local_versions(dir.path())?.is_empty());
    assert_eq!(fs::read_dir(dir.path().join("plugins"))?.count(), 0);
    {
        let actions = rpc.0.lock().unwrap();
        assert_eq!(actions.len(), 2);
        assert!(actions
            .iter()
            .all(|reply| reply.text.contains("-apt install <name>")));
        assert!(actions
            .iter()
            .all(|reply| !reply.text.contains("modify:") && !reply.text.contains("pyro:")));
    }
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
#[ignore = "requires a real pagermaid-legacy-host and its pinned Python SDK environment"]
async fn local_approval_preserves_document_identity_both_legacy_sdks_and_activation_rollback(
) -> Result<()> {
    let worker = PathBuf::from(
        std::env::var_os("PAGERMAID_TEST_LEGACY_HOST").context("select a built legacy host")?,
    );
    for (bytes, local_bytes, name, expected_sdk) in [
        (MODIFY, MODIFY, "private_modify", Some("modify")),
        (PYRO, PYRO, "private_pyro", Some("pyro")),
        (MODIFY, PYRO, "private_modify", None),
        (BROKEN, BROKEN, "broken", None),
    ] {
        let (dir, _base, server) = setup().await?;
        let filename = format!("{name}.py");
        let local = dir.path().join("packages").join(&filename);
        fs::create_dir_all(local.parent().unwrap())?;
        fs::write(&local, local_bytes)?;
        let rpc = Arc::new(DocumentHost::new(&filename, bytes, false));
        let runtime = Runtime::open(Instance::open(dir.path())?, Some(&worker), rpc.clone())?;
        runtime.start_plugins().await?;
        runtime.dispatch(command_event(13, false)).await?;
        let extension = dir.path().join("plugins").join(&filename);
        if let Some(dialect) = expected_sdk {
            assert_eq!(fs::read(&extension)?, bytes);
            let registered = runtime.registered().await;
            assert!(registered
                .iter()
                .any(|r| r["plugin"] == name && r["dialect"] == dialect));
            assert!(rpc.actions.lock().unwrap()[0].text.contains("installed"));
        } else {
            assert!(!extension.exists());
            assert!(!local_apt::managed_names(dir.path())?.contains(name));
            let reply = &rpc.actions.lock().unwrap()[0].text;
            assert!(!reply.contains("fixture private import failure"));
            assert!(!reply.contains("was installed"));
        }
        assert_eq!(fs::read(&local)?, local_bytes);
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
    let rpc = Arc::new(DocumentHost::new("catalog_pyro.py", PYRO, false));
    let runtime = Runtime::open(instance, Some(&worker), rpc.clone())?;
    runtime.start_plugins().await?;
    let issue_free = || async {
        assert!(runtime.issues().await.is_empty());
    };
    let name_command = |id, text| Event { id, ..event(text) };
    runtime
        .dispatch(name_command(11, "-apt install catalog_modify"))
        .await?;
    runtime.dispatch(command_event(13, false)).await?;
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
    {
        let replies = rpc.actions.lock().unwrap();
        assert_eq!(replies.len(), 2);
        assert!(replies
            .iter()
            .all(|reply| !reply.text.contains("SHA-256") && !reply.text.contains("packages/")));
    }

    revision.store(2, Ordering::SeqCst);
    runtime
        .dispatch(name_command(14, "-apt update catalog_modify"))
        .await?;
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
    runtime
        .dispatch(name_command(15, "-apt update catalog_modify"))
        .await?;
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
    assert!(!rpc
        .actions
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .text
        .contains("fixture private import failure"));
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}
