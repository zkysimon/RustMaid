use pyo3::{exceptions::PyValueError, prelude::*, types::PyBytes};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialect {
    Pyro,
    Modify,
}

impl Dialect {
    pub fn name(self) -> &'static str {
        match self {
            Self::Pyro => "pyro",
            Self::Modify => "modify",
        }
    }
}

pub(crate) fn settings(root: &Path) -> PyResult<BTreeMap<String, Dialect>> {
    let mut result = BTreeMap::new();
    for filename in ["plugin_origins.json", "plugin_dialects.json"] {
        let path = root.join("data").join(filename);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let map: BTreeMap<String, serde_json::Value> =
            serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes))
                .map_err(|error| PyValueError::new_err(format!("{}: {error}", path.display())))?;
        for (key, value) in map {
            let dialect = match value.as_str() {
                Some("pyro") => Dialect::Pyro,
                Some("modify") => Dialect::Modify,
                _ => continue,
            };
            result.insert(key, dialect);
        }
    }
    Ok(result)
}

#[derive(Default)]
pub(crate) struct Evidence {
    native: BTreeSet<&'static str>,
    apis: BTreeSet<&'static str>,
    context: bool,
    text_mode: bool,
    pub declares: bool,
    pub dependencies: BTreeSet<String>,
}

impl Evidence {
    pub fn dialect(&self) -> Dialect {
        for signal in [&self.native, &self.apis] {
            if signal.len() == 1 {
                return if signal.contains("modify") {
                    Dialect::Modify
                } else {
                    Dialect::Pyro
                };
            }
        }
        if self.context || (self.text_mode && self.apis.is_empty() && self.native.is_empty()) {
            Dialect::Modify
        } else {
            Dialect::Pyro
        }
    }

    fn reference(&mut self, path: &str) {
        let root = path.split('.').next().unwrap_or(path);
        let local = path
            .strip_prefix("plugins.")
            .unwrap_or(path)
            .split('.')
            .next()
            .unwrap_or(path);
        self.dependencies.insert(local.to_owned());
        match root {
            "pyrogram" => {
                self.native.insert("pyro");
            }
            "telethon" => {
                self.native.insert("modify");
            }
            _ => {}
        }
        match path {
            "pagermaid.listener.raw_listener" => {
                self.apis.insert("pyro");
            }
            "pagermaid.listener.config"
            | "pagermaid.utils.obtain_message"
            | "pagermaid.utils.attach_log" => {
                self.apis.insert("modify");
            }
            _ => {}
        }
    }
}

/// Keep identical CPython syntax/encoding preflight for explicitly selected
/// entrypoints and those that still need dialect and helper classification.
pub(crate) fn parse<'py>(
    py: Python<'py>,
    source: &[u8],
    path: &Path,
) -> PyResult<Bound<'py, PyAny>> {
    py.import("ast")?
        .call_method1("parse", (PyBytes::new(py, source), path))
}

/// Classify actual imports and declarations, including those made through aliases.
pub(crate) fn inspect(py: Python<'_>, source: &[u8], path: &Path) -> PyResult<Evidence> {
    let ast = py.import("ast")?;
    let tree = parse(py, source, path)?;
    let mut evidence = Evidence::default();
    let mut decorators = BTreeSet::from(["listener".to_owned(), "raw_listener".to_owned()]);
    let mut calls = BTreeSet::new();
    let entry_is_package = path.file_name().is_some_and(|n| n == "__init__.py");
    for node in ast.call_method1("walk", (tree,))?.try_iter()? {
        let node = node?;
        match node.get_type().name()?.to_str()? {
            "Import" => {
                for alias in node.getattr("names")?.try_iter()? {
                    evidence.reference(&alias?.getattr("name")?.extract::<String>()?);
                }
            }
            "ImportFrom" => {
                let base = node
                    .getattr("module")?
                    .extract::<Option<String>>()?
                    .unwrap_or_default();
                let level: usize = node.getattr("level")?.extract()?;
                for alias in node.getattr("names")?.try_iter()? {
                    let alias = alias?;
                    let member: String = alias.getattr("name")?.extract()?;
                    if base == "pagermaid.listener"
                        && matches!(member.as_str(), "listener" | "raw_listener")
                    {
                        if let Some(asname) =
                            alias.getattr("asname")?.extract::<Option<String>>()?
                        {
                            decorators.insert(asname);
                        }
                    }
                    if entry_is_package && level > 0 {
                        continue;
                    }
                    if base.is_empty() {
                        evidence.reference(&member);
                    } else {
                        evidence.reference(&format!("{base}.{member}"));
                    }
                }
            }
            "Attribute" => {
                let name: String = node.getattr("attr")?.extract()?;
                match name.as_str() {
                    "on" | "get_reply_message" | "pattern_match" | "raw_text" | "respond"
                    | "chat_id" => {
                        evidence.apis.insert("modify");
                    }
                    "on_message" | "on_edited_message" | "on_raw_update" | "reply_to_message"
                    | "from_user" | "reply_text" => {
                        evidence.apis.insert("pyro");
                    }
                    _ => {}
                }
            }
            "Call" => {
                let func = node.getattr("func")?;
                if let Ok(name) = func.getattr("attr").or_else(|_| func.getattr("id")) {
                    let name: String = name.extract()?;
                    // Telethon accepts a text parse mode; Pyrogram generally expects an enum.
                    // This is weaker evidence than an explicit SDK or framework API.
                    if matches!(name.as_str(), "edit" | "reply" | "respond")
                        && func
                            .getattr("value")
                            .and_then(|v| v.getattr("id"))
                            .and_then(|id| id.extract::<String>())
                            .is_ok_and(|s| {
                                matches!(s.as_str(), "message" | "msg" | "event" | "context")
                            })
                    {
                        for keyword in node.getattr("keywords")?.try_iter()? {
                            let keyword = keyword?;
                            if keyword
                                .getattr("arg")?
                                .extract::<Option<String>>()?
                                .as_deref()
                                == Some("parse_mode")
                                && keyword
                                    .getattr("value")?
                                    .getattr("value")
                                    .and_then(|v| v.extract::<String>())
                                    .is_ok_and(|v| {
                                        ["html", "markdown", "md"]
                                            .iter()
                                            .any(|s| v.eq_ignore_ascii_case(s))
                                    })
                            {
                                evidence.text_mode = true;
                            }
                        }
                    }
                    if matches!(name.as_str(), "__import__" | "import_module") {
                        if let Ok(arg) = node.getattr("args")?.get_item(0) {
                            if let Ok(value) =
                                arg.getattr("value").and_then(|v| v.extract::<String>())
                            {
                                evidence.reference(value.trim_start_matches('.'));
                            }
                        }
                    }
                    evidence.declares |= matches!(
                        name.as_str(),
                        "add_handler"
                            | "add_event_handler"
                            | "on_message"
                            | "on_raw_update"
                            | "on_edited_message"
                            | "sub_command"
                            | "on"
                            | "on_startup"
                            | "on_shutdown"
                            | "command_preprocessor"
                            | "command_postprocessor"
                            | "load_success"
                            | "scheduled_job"
                            | "add_job"
                    );
                    calls.insert(name);
                }
            }
            "keyword" => {
                if let Some(key) = node.getattr("arg")?.extract::<Option<String>>()? {
                    if matches!(
                        key.as_str(),
                        "support_inline" | "blacklist_chats" | "from_users" | "forwards"
                    ) {
                        evidence.apis.insert("modify");
                    }
                }
            }
            "AsyncFunctionDef" | "FunctionDef" => {
                let args = node.getattr("args")?.getattr("args")?;
                if args.len()? == 1 {
                    let name: String = args.get_item(0)?.getattr("arg")?.extract()?;
                    evidence.context |= matches!(name.as_str(), "context" | "event");
                }
            }
            _ => {}
        }
    }
    evidence.declares |= !calls.is_disjoint(&decorators);
    Ok(evidence)
}

/// A package that reexports all commands from a sibling still carries its SDK dialect.
pub(crate) fn inspect_package(
    py: Python<'_>,
    entry: &Path,
    evidence: &mut Evidence,
) -> PyResult<()> {
    let top_native = !evidence.native.is_empty();
    let top_api = !evidence.apis.is_empty();
    let mut directories = vec![entry.parent().unwrap().to_path_buf()];
    while let Some(directory) = directories.pop() {
        for item in fs::read_dir(directory)? {
            let item = item?;
            let path = item.path();
            let kind = item.file_type()?;
            let filename = item.file_name();
            let Some(name) = filename.to_str() else {
                continue;
            };
            if name.starts_with('.') || name.ends_with(".disabled") {
                continue;
            }
            if kind.is_dir() {
                if name != "__pycache__" && crate::imports::permits_python_directory(&path) {
                    directories.push(path);
                }
                continue;
            }
            if !kind.is_file() || path == entry || !path.extension().is_some_and(|ext| ext == "py")
            {
                continue;
            }
            let child = match inspect(py, &fs::read(&path)?, &path) {
                Ok(result) => result,
                Err(error) if error.is_instance_of::<pyo3::exceptions::PySyntaxError>(py) => {
                    continue
                }
                Err(error) => return Err(error),
            };
            if !top_native {
                evidence.native.extend(child.native);
            }
            if !top_api {
                evidence.apis.extend(child.apis);
            }
            evidence.context |= child.context;
            evidence.text_mode |= child.text_mode;
            evidence.declares |= child.declares;
            evidence.dependencies.extend(child.dependencies);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn detect(py: Python<'_>, source: &[u8], path: &Path) -> PyResult<Dialect> {
    Ok(inspect(py, source, path)?.dialect())
}
