use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
};

use pagermaid_legacy_services::service_modules;
use pagermaid_services::Services;
use pyo3::{
    prelude::*,
    types::{PyDict, PyList},
};

struct Feed {
    url: String,
    stop: Arc<AtomicBool>,
    host: Option<JoinHandle<()>>,
}
impl Feed {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let host = thread::spawn(move || {
            for stream in listener.incoming() {
                if done.load(Ordering::Acquire) {
                    break;
                }
                let mut socket = stream.unwrap();
                let mut reader = BufReader::new(&socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let target = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                while !line.trim().is_empty() {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                }
                let (status, body) = match target.as_str() {
                    "/py/list.json" | "/mod/list.json" => (
                        "200 OK",
                        r#"{"list":[{"name":"fixture","version":2,"section":"test","maintainer":"fixture","size":"1 KB","supported":true,"des-short":"fixture only"}]}"#,
                    ),
                    "/py/fixture/main.py" => ("200 OK", "value = 'pyro fixture'\n"),
                    "/mod/fixture.py" => ("200 OK", "value = 'modify fixture'\n"),
                    _ => ("404 Not Found", "missing"),
                };
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        Self {
            url: format!("http://{addr}/"),
            stop,
            host: Some(host),
        }
    }
}
impl Drop for Feed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.url.trim_start_matches("http://").trim_end_matches('/'));
        self.host.take().unwrap().join().unwrap();
    }
}

#[pyfunction]
fn reload_aliases(data: PathBuf, routes: &Bound<'_, PyDict>) -> PyResult<()> {
    let aliases = Services::open(data)
        .and_then(|s| s.aliases())
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
    routes.clear();
    routes.call_method1("update", (aliases,))?;
    Ok(())
}

fn keyword<'py>(py: Python<'py>, name: &str, value: &str) -> PyResult<Bound<'py, PyDict>> {
    let kw = PyDict::new(py);
    kw.set_item(name, value)?;
    Ok(kw)
}
fn module<'py>(modules: &Bound<'py, PyDict>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    Ok(modules
        .get_item(format!("pagermaid.common.{name}"))?
        .unwrap())
}
fn wait<'py>(
    event_loop: &Bound<'py, PyAny>,
    pending: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    event_loop.call_method1("run_until_complete", (pending,))
}
fn signature(
    inspect: &Bound<'_, PyAny>,
    value: &Bound<'_, PyAny>,
    shape: &Bound<'_, PyAny>,
    target: &str,
) -> PyResult<()> {
    let signature = inspect.call_method1("signature", (value,))?;
    let mut actual = Vec::new();
    let empty = inspect.getattr("Parameter")?.getattr("empty")?;
    for parameter in signature
        .getattr("parameters")?
        .call_method0("values")?
        .try_iter()?
    {
        let parameter = parameter?;
        let mut fields = vec![
            parameter.getattr("name")?.extract::<String>()?,
            parameter
                .getattr("kind")?
                .getattr("name")?
                .extract::<String>()?,
        ];
        let default = parameter.getattr("default")?;
        if !default.is(&empty) {
            fields.push(default.repr()?.extract::<String>()?);
        }
        actual.push(fields);
    }
    let expected: Vec<Vec<String>> = shape
        .get_item("signature")?
        .get_item("parameters")?
        .extract()?;
    assert_eq!(actual, expected, "signature of {target}");
    if let Ok(mode) = shape.get_item("execution") {
        assert_eq!(
            inspect
                .call_method1("iscoroutinefunction", (value,))?
                .is_truthy()?,
            mode.extract::<String>()? == "async",
            "execution of {target}"
        );
    }
    Ok(())
}

fn check_api(py: Python<'_>, view: &Bound<'_, PyDict>, dialect: &str) -> PyResult<()> {
    let inspect = py.import("inspect")?;
    let baseline = pyo3::types::PyBytes::new(
        py,
        include_bytes!("../../../tests/unified/surface_v1514.json.gz"),
    );
    let decoded = py.import("gzip")?.call_method1("decompress", (baseline,))?;
    let rows = py
        .import("json")?
        .call_method1("loads", (decoded,))?
        .get_item(dialect)?
        .get_item("declared")?
        .get_item("symbols")?
        .downcast_into::<PyDict>()?;
    let mut measured = BTreeMap::<String, usize>::new();
    for (key, expected) in rows.iter() {
        let target: String = key.extract()?;
        let (path, member) = target.split_once(':').unwrap();
        let Some(leaf) = path.strip_prefix("pagermaid.common.") else {
            continue;
        };
        if !matches!(leaf, "alias" | "plugin" | "ignore" | "status") {
            continue;
        }
        let base = module(view, leaf)?;
        let mut raw = base;
        for part in member.split('.') {
            raw = inspect.call_method1("getattr_static", (raw, part))?;
        }
        let kind = expected.get_item("kind")?.extract::<String>()?;
        match kind.as_str() {
            "class" => {
                assert!(inspect.call_method1("isclass", (&raw,))?.is_truthy()?);
                signature(&inspect, &raw, &expected, &target)?;
            }
            "property" => {
                assert_eq!(raw.get_type().name()?.to_str()?, "property");
                signature(
                    &inspect,
                    &raw.getattr("fget")?,
                    &expected.get_item("get")?,
                    &target,
                )?;
            }
            "staticmethod" => {
                assert_eq!(raw.get_type().name()?.to_str()?, "staticmethod");
                signature(&inspect, &raw.getattr("__func__")?, &expected, &target)?;
            }
            "method" | "function" => {
                assert!(inspect.call_method1("isroutine", (&raw,))?.is_truthy()?);
                signature(&inspect, &raw, &expected, &target)?;
            }
            unexpected => panic!("unexpected {dialect} reference shape {unexpected} for {target}"),
        }
        *measured.entry(leaf.into()).or_default() += 1;
    }
    assert_eq!(measured["plugin"], 49);
    assert_eq!(measured["alias"], 11);
    assert_eq!(measured["ignore"], if dialect == "modify" { 2 } else { 1 });
    assert_eq!(measured["status"], 4);
    Ok(())
}

#[pyfunction(signature=(source, dest, _reply=None))]
fn copy_document(
    source: PathBuf,
    dest: PathBuf,
    _reply: Option<&Bound<'_, PyAny>>,
) -> PyResult<PathBuf> {
    fs::copy(source, &dest)?;
    Ok(dest)
}

fn sdk_helpers(
    py: Python<'_>,
    event_loop: &Bound<'_, PyAny>,
    root: &Path,
    bridge: &Bound<'_, PyAny>,
    view: &Bound<'_, PyDict>,
    dialect: &str,
) -> PyResult<()> {
    let namespace = || py.import("types")?.call_method0("SimpleNamespace");
    let partial = py.import("functools")?.getattr("partial")?;
    let reply = namespace()?;
    let message = namespace()?;
    let doc = namespace()?;
    let from = root.join("downloads").join("signed-fixture");
    let dest = root.join("downloads").join(format!("{dialect}-message.py"));
    fs::write(&from, b"attachment fixture\n").unwrap();
    let copy = partial.call1((wrap_pyfunction!(copy_document, py)?, &from, &dest))?;
    let bot = bridge.getattr(dialect)?;
    let dialog = namespace()?;
    if dialect == "pyro" {
        doc.setattr("file_name", "example.py")?;
        reply.setattr("document", doc)?;
        reply.setattr("download", copy)?;
        message.setattr("reply_to_message", reply)?;
        message.setattr("document", py.None())?;
        let opts = PyDict::new(py);
        opts.set_item("id", -42)?;
        opts.set_item(
            "type",
            py.import("pyrogram.enums")?
                .getattr("ChatType")?
                .getattr("GROUP")?,
        )?;
        opts.set_item("title", "group fixture")?;
        dialog.setattr(
            "chat",
            py.import("pyrogram.types")?
                .getattr("Chat")?
                .call((), Some(&opts))?,
        )?;
    } else {
        let types = py.import("telethon.tl.types")?;
        let attr = types.call_method1("DocumentAttributeFilename", ("example.py",))?;
        doc.setattr("attributes", PyList::new(py, [attr])?)?;
        let media = namespace()?;
        media.setattr("document", doc)?;
        reply.setattr("media", media)?;
        let opts = PyDict::new(py);
        opts.set_item("result", reply)?;
        message.setattr(
            "get_reply_message",
            partial.call((py.import("asyncio")?.getattr("sleep")?, 0), Some(&opts))?,
        )?;
        let client = namespace()?;
        client.setattr("download_media", copy)?;
        message.setattr("client", client)?;
        let chat_type = types.getattr("Chat")?;
        let entity = chat_type.call_method1("__new__", (&chat_type,))?;
        entity.setattr("id", 42)?;
        entity.setattr("title", "group fixture")?;
        dialog.setattr("entity", entity)?;
    }
    let manager = module(view, "plugin")?.getattr("PluginManager")?;
    assert_eq!(
        wait(
            event_loop,
            manager.call_method1("download_from_message", (message,))?
        )?
        .extract::<PathBuf>()?,
        dest
    );
    assert_eq!(fs::read(&dest).unwrap(), b"attachment fixture\n");
    let opts = PyDict::new(py);
    opts.set_item("result", PyList::new(py, [dialog])?)?;
    bot.setattr(
        "get_dialogs_list",
        partial.call((py.import("asyncio")?.getattr("sleep")?, 0), Some(&opts))?,
    )?;
    let groups = wait(
        event_loop,
        module(view, "ignore")?.call_method0("get_group_list")?,
    )?;
    assert_eq!(groups.len()?, 1);
    assert_eq!(
        groups.get_item(0)?.get_item("title")?.extract::<String>()?,
        "group fixture"
    );
    Ok(())
}

fn setup(root: &Path, feed: &Feed) {
    fs::create_dir_all(root.join("data")).unwrap();
    fs::create_dir_all(root.join("plugins")).unwrap();
    fs::write(root.join("data/config.yml"),format!("git_source: {0}py/\nplugin_sources: {{pyro: '{0}py/', modify: '{0}mod/'}}\nplugin_catalog_remotes: [['{0}native-only/', native]]\nstart_form: '%d:%H:%M:%S'\n",feed.url)).unwrap();
    fs::write(
        root.join("plugins/manual.py.disabled"),
        b"manual_value = 3\n",
    )
    .unwrap();
    fs::write(root.join("plugins/version.json"), br#"{"orphan": 8}"#).unwrap();
}

#[test]
fn both_dialects_share_instance_records_and_operate_on_catalog_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let feed = Feed::start();
    setup(root, &feed);
    Python::with_gil(|py| -> PyResult<()> {
        let asyncio = py.import("asyncio")?;
        let event_loop = asyncio.call_method0("new_event_loop")?;
        asyncio.call_method1("set_event_loop", (&event_loop,))?;
        let bridge = py.import("types")?.call_method0("SimpleNamespace")?;
        let routes = PyDict::new(py);
        let reload = py.import("functools")?.call_method1(
            "partial",
            (
                wrap_pyfunction!(reload_aliases, py)?,
                root.join("data"),
                &routes,
            ),
        )?;
        bridge.setattr("reload_all", reload)?;
        for dialect in ["pyro", "modify"] {
            bridge.setattr(
                dialect,
                py.import("types")?.call_method0("SimpleNamespace")?,
            )?;
        }
        let shared = PyDict::new(py);
        let pyro = service_modules(py, root, &bridge, "pyro", &shared)?.into_bound(py);
        let modify = service_modules(py, root, &bridge, "modify", &shared)?.into_bound(py);
        check_api(py, &pyro, "pyro")?;
        check_api(py, &modify, "modify")?;
        let alias = module(&pyro, "alias")?.getattr("AliasManager")?;
        alias.call_method1("add_alias", ("ping", "p"))?;
        let other = module(&modify, "alias")?.getattr("AliasManager")?;
        assert_eq!(
            other
                .call0()?
                .call_method1("test_alias", ("ping  abc",))?
                .extract::<String>()?,
            "p  abc"
        );
        assert_eq!(
            other
                .call0()?
                .call_method0("get_all_alias_text")?
                .extract::<String>()?,
            "\u{60}ping\u{60} > \u{60}p\u{60}"
        );
        alias.call_method1("add_alias", ("ping", "label:ping"))?;
        assert_eq!(
            other
                .call0()?
                .call_method1("test_alias", ("ping abc",))?
                .extract::<String>()?,
            "label:ping abc"
        );
        assert!(alias.call_method1("add_alias", ("ping", "/bad")).is_err());
        let row = keyword(py, "command", "greet")?;
        row.set_item("alias", "hi")?;
        wait(
            &event_loop,
            alias.call_method1("save_from_web", (PyList::new(py, [row])?,))?,
        )?;
        assert_eq!(
            routes.get_item("greet")?.unwrap().extract::<String>()?,
            "hi"
        );
        assert_eq!(
            serde_json::from_slice::<BTreeMap<String, String>>(
                &fs::read(root.join("data/alias.json")).unwrap()
            )
            .unwrap()["greet"],
            "hi"
        );
        other.call_method1("delete_alias", ("greet",))?;
        assert!(other
            .call_method1("delete_alias", ("missing",))
            .unwrap_err()
            .is_instance_of::<pyo3::exceptions::PyKeyError>(py));

        let p = module(&pyro, "plugin")?;
        let manager = p.getattr("plugin_manager")?;
        let other_p = module(&modify, "plugin")?;
        let other_manager = other_p.getattr("plugin_manager")?;
        manager.call_method0("load_local_plugins")?;
        assert_eq!(
            manager
                .call_method1("get_local_version", ("orphan",))?
                .extract::<f64>()?,
            8.
        );
        assert!(manager
            .call_method1("enable_plugin", ("manual",))?
            .is_truthy()?);
        other_manager.call_method0("load_local_plugins")?;
        assert!(other_manager
            .call_method1("disable_plugin", ("manual",))?
            .is_truthy()?);
        assert!(root.join("plugins/manual.py.disabled").is_file());
        manager.call_method1("set_local_version", ("manual", 1.))?;
        other_manager.call_method0("load_local_version_map")?;
        other_manager
            .getattr("version_map")?
            .set_item("edited", 7.)?;
        manager.call_method1("set_local_version", ("concurrent", 4.))?;
        other_manager.call_method0("save_local_version_map")?;
        assert_eq!(
            other_manager
                .getattr("version_map")?
                .get_item("concurrent")?
                .extract::<f64>()?,
            4.
        );
        assert!(!manager
            .call_method1("get_plugin_load_status", ("../outside",))?
            .is_truthy()?);

        let downloads = root.join("downloads");
        fs::create_dir(&downloads).unwrap();
        let attachment = downloads.join("attached.py.disabled");
        fs::write(
            &attachment,
            b"import telethon\nraise AssertionError('inert attachment was executed')\n",
        )
        .unwrap();
        fs::write(
            root.join("data/plugin_dialects.json"),
            br#"{"attached":"pyro","unrelated":"modify"}"#,
        )
        .unwrap();
        assert_eq!(
            manager
                .call_method1("install_attachment", (&attachment, "pyro"))?
                .extract::<String>()?,
            "attached"
        );
        assert!(!attachment.exists());
        assert!(root.join("plugins/attached.py.disabled").is_file());
        let loaders: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("data/plugin_dialects.json")).unwrap())
                .unwrap();
        assert_eq!(loaders["attached"], "pyro");
        assert_eq!(loaders["unrelated"], "modify");
        let origins: serde_json::Value = serde_json::from_slice(
            &fs::read(root.join("data/plugin_catalog_sources.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(origins["attached"]["dialect"], "modify");
        assert!(origins["attached"].get("url").is_none());
        assert!(!manager
            .call_method1("get_plugin_install_status", ("attached",))?
            .is_truthy()?);
        assert!(manager
            .call_method1("install_attachment", ("../outside.py", "pyro"))
            .is_err());
        assert!(manager
            .call_method1("remove_plugin", ("attached",))?
            .is_truthy()?);
        let collision = downloads.join("manual.py");
        fs::write(&collision, b"value = 'not the existing file'\n").unwrap();
        assert!(manager
            .call_method1("install_attachment", (&collision, "pyro"))
            .is_err());
        assert_eq!(
            fs::read(root.join("plugins/manual.py.disabled")).unwrap(),
            b"manual_value = 3\n"
        );
        assert!(collision.is_file());
        sdk_helpers(py, &event_loop, root, &bridge, &pyro, "pyro")?;
        sdk_helpers(py, &event_loop, root, &bridge, &modify, "modify")?;
        let remotes = p.getattr("plugin_remote_manager")?;
        let extra = format!("{}extra", feed.url);
        assert!(remotes.call_method1("add_remote", (&extra,))?.is_truthy()?);
        assert!(!remotes
            .call_method1("add_remote", (format!("{extra}/"),))?
            .is_truthy()?);
        assert!(remotes
            .call_method1("disable_remote", (&extra,))?
            .is_truthy()?);
        let external = other_p
            .getattr("plugin_remote_manager")?
            .call_method0("get_remotes")?
            .get_item(0)?;
        assert!(!external.getattr("status")?.is_truthy()?);
        assert!(external
            .getattr("text")?
            .extract::<String>()?
            .starts_with("❌"));
        assert!(remotes
            .call_method1("remove_remote", (&extra,))?
            .is_truthy()?);

        // A live worker follows the parent's preference without a plugin reload.
        let services = Services::open(root.join("data")).unwrap();
        let preferred = format!("{}mod/", feed.url);
        services
            .set_config("plugin_preferred_source", &serde_json::json!(preferred))
            .unwrap();
        for view in [&manager, &other_manager] {
            let sources: Vec<(String, String)> = view.call_method0("catalog_sources")?.extract()?;
            assert_eq!(sources[0], (preferred.clone(), "modify".to_owned()));
        }
        services.delete_config("plugin_preferred_source").unwrap();
        let raw = wait(
            &event_loop,
            manager.call_method1("fetch_remote_url", (format!("{}py/", feed.url),))?,
        )?;
        assert_eq!(
            raw.get_item(0)?
                .get_item("des-short")?
                .extract::<String>()?,
            "fixture only"
        );
        let list = wait(
            &event_loop,
            manager.call_method0("load_remote_plugins_no_cache")?,
        )?;
        assert_eq!(list.len()?, 2);
        let selected = manager.call_method1("get_remote_plugin", ("modify:fixture",))?;
        assert_eq!(selected.getattr("name")?.extract::<String>()?, "fixture");
        assert_eq!(
            selected
                .call_method0("model_dump")?
                .get_item("name")?
                .extract::<String>()?,
            "modify:fixture"
        );
        assert_eq!(
            wait(&event_loop, selected.call_method0("download")?)?.extract::<Vec<u8>>()?,
            b"value = 'modify fixture'\n"
        );
        for name in ["modify:fixture", "pyro:fixture"] {
            assert!(!wait(
                &event_loop,
                manager.call_method1("install_remote_plugin", (name,))?
            )?
            .is_truthy()?);
        }
        assert!(!wait(&event_loop, selected.call_method0("install")?)?.is_truthy()?);
        assert!(!root.join("plugins/fixture.py").exists());
        assert!(wait(
            &event_loop,
            manager.call_method1("install_remote_plugin", ("fixture",))?
        )?
        .is_truthy()?);
        assert_eq!(
            fs::read(root.join("plugins/fixture.py")).unwrap(),
            b"value = 'pyro fixture'\n"
        );
        assert!(!py
            .import("sys")?
            .getattr("modules")?
            .contains("plugins.fixture")?);
        assert!(!manager
            .call_method1("remove_plugin", ("modify:fixture",))?
            .is_truthy()?);
        manager.call_method1("set_local_version", ("fixture", 1.))?;
        assert!(manager
            .call_method1("plugin_need_update", ("pyro:fixture",))?
            .is_truthy()?);
        assert!(wait(
            &event_loop,
            manager.call_method1("update_remote_plugin", ("pyro:fixture",))?
        )?
        .is_truthy()?);
        assert!(!wait(
            &event_loop,
            manager.call_method1("update_remote_plugin", ("pyro:fixture",))?
        )?
        .is_truthy()?);
        assert!(manager
            .call_method1("remove_plugin", ("pyro:fixture",))?
            .is_truthy()?);
        assert!(!root.join("plugins/fixture.py").exists());

        let ignore = module(&pyro, "ignore")?.getattr("ignore_groups_manager")?;
        wait(&event_loop, ignore.call_method1("set_status", (-42, true))?)?;
        let other_ignore = module(&modify, "ignore")?.getattr("ignore_groups_manager")?;
        assert!(other_ignore.call_method1("check_id", (-42,))?.is_truthy()?);
        assert!(other_ignore.call_method1("del_id", (-42,))?.is_truthy()?);
        let status = module(&pyro, "status")?;
        assert_eq!(
            wait(
                &event_loop,
                status.call_method1("human_time_duration", (86_461,))?
            )?
            .extract::<String>()?,
            "1:0:1:1"
        );
        let measured = wait(&event_loop, status.call_method0("get_status")?)?;
        assert_eq!(measured.getattr("version")?.extract::<String>()?, "1.5.14");
        assert!(measured
            .getattr("process_ram_percent")?
            .extract::<String>()?
            .ends_with('%'));
        let client = shared.get_item("client")?.unwrap();
        wait(&event_loop, client.call_method0("aclose")?)?;
        shared.get_item("sqlite")?.unwrap().call_method0("close")?;
        wait(
            &event_loop,
            event_loop.call_method0("shutdown_default_executor")?,
        )?;
        event_loop.call_method0("close")?;
        asyncio.call_method1("set_event_loop", (py.None(),))?;
        Ok(())
    })
    .unwrap();
}
