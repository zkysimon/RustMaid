//! A bounded compatibility check, not a Python sandbox. A passive command
//! cannot create persistent resources. A pristine command may have arbitrary
//! callback code but must never have been dispatched or exposed as a callable.
//! Both tiers reject effectful import-time expressions and non-framework hooks.
use std::collections::HashSet;

use pyo3::{
    prelude::*,
    types::{PyAny, PyBool, PyBytes, PyFloat, PyInt, PyString},
};

type Node<'py> = Bound<'py, PyAny>;
type Rows = Vec<(String, String)>;

fn kind(node: &Node<'_>, name: &str) -> bool {
    node.get_type()
        .name()
        .and_then(|s| Ok(s.to_str()? == name))
        .unwrap_or(false)
}

fn attr(node: &Node<'_>, name: &str) -> Option<String> {
    node.getattr(name).ok()?.extract().ok()
}

fn kids<'py>(node: &Node<'py>, name: &str) -> Option<Vec<Node<'py>>> {
    node.getattr(name).ok()?.extract().ok()
}

fn one<'py>(node: &Node<'py>, name: &str) -> Option<Node<'py>> {
    let mut values = kids(node, name)?;
    if values.len() != 1 {
        return None;
    }
    values.pop()
}

fn empty(node: &Node<'_>, name: &str) -> bool {
    kids(node, name).is_some_and(|values| values.is_empty())
}

fn none(node: &Node<'_>, name: &str) -> bool {
    node.getattr(name).is_ok_and(|value| value.is_none())
}

fn optional_empty(node: &Node<'_>, name: &str) -> bool {
    !node.hasattr(name).unwrap_or(true) || empty(node, name)
}

fn string(node: &Node<'_>) -> Option<String> {
    if !kind(node, "Constant") {
        return None;
    }
    let value = node.getattr("value").ok()?;
    if !value.is_exact_instance_of::<PyString>() {
        return None;
    }
    value.extract().ok()
}

fn literal(node: &Node<'_>) -> bool {
    if !kind(node, "Constant") {
        return false;
    }
    node.getattr("value").is_ok_and(|v| {
        v.is_none()
            || v.is_exact_instance_of::<PyString>()
            || v.is_exact_instance_of::<PyInt>()
            || v.is_exact_instance_of::<PyBool>()
            || v.is_exact_instance_of::<PyFloat>()
            || v.is_exact_instance_of::<PyBytes>()
    })
}

fn docstring(node: &Node<'_>) -> bool {
    kind(node, "Expr")
        && node
            .getattr("value")
            .ok()
            .and_then(|v| string(&v))
            .is_some()
}

fn valid_command(command: &str) -> bool {
    !command.is_empty()
        && command.len() <= 64
        && command
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

const BOOL_OPTIONS: &[&str] = &[
    "groups_only",
    "need_admin",
    "ignore_edited",
    "is_plugin",
    "outgoing",
];
const STR_OPTIONS: &[&str] = &["command", "description", "parameters"];
const TYPES: &[&str] = &[
    "int", "str", "bool", "list", "float", "dict", "bytes", "tuple",
];

fn decorator(node: &Node<'_>, pristine: bool) -> Option<(String, bool)> {
    let deco = one(node, "decorator_list")?;
    let func = deco.getattr("func").ok()?;
    if !kind(&deco, "Call")
        || !kind(&func, "Name")
        || attr(&func, "id").as_deref() != Some("listener")
        || !empty(&deco, "args")
    {
        return None;
    }
    let mut seen = HashSet::new();
    let mut command = None;
    let mut ignore_edited = false;
    for kw in kids(&deco, "keywords")? {
        let name = attr(&kw, "arg")?;
        if !seen.insert(name.clone()) {
            return None;
        }
        let value = kw.getattr("value").ok()?;
        if STR_OPTIONS.contains(&name.as_str()) {
            let value = string(&value)?;
            if name == "command" {
                command = Some(value);
            }
        } else if pristine && BOOL_OPTIONS.contains(&name.as_str()) {
            if !kind(&value, "Constant") {
                return None;
            }
            let value = value.getattr("value").ok()?;
            if !value.is_exact_instance_of::<PyBool>() {
                return None;
            }
            let b: bool = value.extract().ok()?;
            if name == "ignore_edited" {
                ignore_edited = b;
            }
            if matches!(name.as_str(), "is_plugin" | "outgoing") && !b {
                return None;
            }
        } else {
            return None;
        }
    }
    let command = command?;
    valid_command(&command).then_some((command, ignore_edited))
}

fn append(
    rows: &mut Rows,
    commands: &mut HashSet<String>,
    command: String,
    ignore_edited: bool,
) -> Option<()> {
    if !commands.insert(command.clone()) {
        return None;
    }
    rows.push((command.clone(), "message".into()));
    if !ignore_edited {
        rows.push((command, "edited".into()));
    }
    Some(())
}

fn single_arg<'py>(node: &Node<'py>) -> Option<Node<'py>> {
    let args = node.getattr("args").ok()?;
    if !empty(&args, "posonlyargs")
        || !empty(&args, "kwonlyargs")
        || !empty(&args, "defaults")
        || !none(&args, "vararg")
        || !none(&args, "kwarg")
    {
        return None;
    }
    one(&args, "args")
}

/// A bounded synchronous lexical file resource cannot outlive the handler:
/// literal path/mode, builtin open/print, no escaping reference, no await
/// inside the context. Clock values are inert primitive results.
fn closed_write(stmt: &Node<'_>, clock: bool, event: &str) -> Option<()> {
    if !kind(stmt, "With") {
        return None;
    }
    let item = one(stmt, "items")?;
    let call = item.getattr("context_expr").ok()?;
    let func = call.getattr("func").ok()?;
    let args = kids(&call, "args")?;
    if !kind(&call, "Call")
        || !kind(&func, "Name")
        || attr(&func, "id").as_deref() != Some("open")
        || args.len() != 2
        || string(&args[0]).is_none()
        || !matches!(string(&args[1]).as_deref(), Some("a" | "w" | "x"))
        || !empty(&call, "keywords")
    {
        return None;
    }
    let target = item.getattr("optional_vars").ok()?;
    let own = attr(&target, "id")?;
    if !kind(&target, "Name")
        || own == event
        || matches!(own.as_str(), "open" | "print" | "monotonic_ns" | "listener")
    {
        return None;
    }
    let body = kids(stmt, "body")?;
    if body.is_empty() || body.len() > 16 {
        return None;
    }
    for row in body {
        if !kind(&row, "Expr") {
            return None;
        }
        let call = row.getattr("value").ok()?;
        let func = call.getattr("func").ok()?;
        if !kind(&call, "Call")
            || !kind(&func, "Name")
            || attr(&func, "id").as_deref() != Some("print")
        {
            return None;
        }
        let kw = one(&call, "keywords")?;
        let value = kw.getattr("value").ok()?;
        if attr(&kw, "arg").as_deref() != Some("file")
            || !kind(&value, "Name")
            || attr(&value, "id")? != own
        {
            return None;
        }
        let args = kids(&call, "args")?;
        for value in args {
            if literal(&value) {
                continue;
            }
            if !clock
                || !kind(&value, "Call")
                || !empty(&value, "args")
                || !empty(&value, "keywords")
            {
                return None;
            }
            let func = value.getattr("func").ok()?;
            if !kind(&func, "Name") || attr(&func, "id").as_deref() != Some("monotonic_ns") {
                return None;
            }
        }
    }
    Some(())
}

fn passive(body: &[Node<'_>]) -> Option<Rows> {
    let body = if body.first().is_some_and(docstring) {
        &body[1..]
    } else {
        body
    };
    let import = body.first()?;
    if !kind(import, "ImportFrom")
        || attr(import, "module").as_deref() != Some("pagermaid.listener")
        || import.getattr("level").ok()?.extract::<u32>().ok()? != 0
    {
        return None;
    }
    let alias = one(import, "names")?;
    if attr(&alias, "name").as_deref() != Some("listener") || !none(&alias, "asname") {
        return None;
    }
    let mut names = HashSet::from([
        "listener".to_owned(),
        "open".to_owned(),
        "print".to_owned(),
        "monotonic_ns".to_owned(),
    ]);
    let mut start = 1;
    let mut clock = false;
    if let Some(import) = body.get(1) {
        if kind(import, "ImportFrom")
            && attr(import, "module").as_deref() == Some("time")
            && import.getattr("level").ok()?.extract::<u32>().ok()? == 0
        {
            let alias = one(import, "names")?;
            if attr(&alias, "name").as_deref() != Some("monotonic_ns") || !none(&alias, "asname") {
                return None;
            }
            start = 2;
            clock = true;
        }
    }
    let mut rows = Vec::new();
    let mut commands = HashSet::new();
    for node in &body[start..] {
        if !kind(node, "AsyncFunctionDef")
            || attr(node, "name")?.starts_with("__")
            || !names.insert(attr(node, "name")?)
            || !none(node, "returns")
            || !none(node, "type_comment")
            || !optional_empty(node, "type_params")
        {
            return None;
        }
        let arg = single_arg(node)?;
        if !none(&arg, "annotation") {
            return None;
        }
        let event = attr(&arg, "arg")?;
        if matches!(
            event.as_str(),
            "open" | "print" | "monotonic_ns" | "listener"
        ) {
            return None;
        }
        let (command, edited) = decorator(node, false)?;
        append(&mut rows, &mut commands, command, edited)?;
        let statements = kids(node, "body")?;
        let statements = if statements.first().is_some_and(docstring) {
            &statements[1..]
        } else {
            &statements
        };
        let [stmt] = statements else {
            return None;
        };
        if kind(stmt, "Pass") || closed_write(stmt, clock, &event).is_some() {
            continue;
        }
        if !kind(stmt, "Expr") {
            return None;
        }
        let wait = stmt.getattr("value").ok()?;
        if !kind(&wait, "Await") {
            return None;
        }
        let call = wait.getattr("value").ok()?;
        if !kind(&call, "Call")
            || !empty(&call, "keywords")
            || string(&one(&call, "args")?).is_none()
        {
            return None;
        }
        let method = call.getattr("func").ok()?;
        if !kind(&method, "Attribute")
            || !matches!(
                attr(&method, "attr").as_deref(),
                Some("edit" | "reply" | "reply_text" | "respond")
            )
        {
            return None;
        }
        let receiver = method.getattr("value").ok()?;
        if !kind(&receiver, "Name") || attr(&receiver, "id")? != event {
            return None;
        }
    }
    (!rows.is_empty()).then_some(rows)
}

fn allowed_import(module: Option<&str>, name: &str) -> bool {
    // Exact trusted SDK/facade and standard-library imports only; local module
    // aliases and imports are independently excluded by scope validation.
    match module {
        None => matches!(name, "asyncio" | "datetime" | "html" | "time"),
        Some("datetime") => matches!(name, "datetime" | "timedelta"),
        Some("pagermaid.listener") => name == "listener",
        Some("pagermaid.enums") => name == "Message",
        Some("pagermaid.utils") => matches!(name, "alias_command" | "logs"),
        Some("telethon") => matches!(name, "types" | "functions"),
        Some("telethon.errors") => name == "FloodWaitError",
        Some("telethon.errors.rpcerrorlist") => matches!(
            name,
            "ChatAdminRequiredError" | "UserAdminInvalidError" | "FloodWaitError"
        ),
        Some("telethon.tl.types") => matches!(
            name,
            "ChannelParticipantsAdmins" | "ChannelParticipantCreator"
        ),
        Some("telethon.tl.functions.channels") => name == "GetParticipantRequest",
        Some("telethon.utils") => name == "get_peer_id",
        _ => false,
    }
}

fn builtin_annotation(node: &Node<'_>) -> bool {
    (kind(node, "Name") && attr(node, "id").is_some_and(|id| TYPES.contains(&id.as_str())))
        || (kind(node, "Constant") && none(node, "value"))
}

fn annotation(node: &Node<'_>, message: bool) -> bool {
    builtin_annotation(node)
        || (message && kind(node, "Name") && attr(node, "id").as_deref() == Some("Message"))
        || (kind(node, "BinOp")
            && node.getattr("op").is_ok_and(|op| kind(&op, "BitOr"))
            && ["left", "right"]
                .iter()
                .all(|name| node.getattr(*name).is_ok_and(|n| builtin_annotation(&n))))
}

fn pristine(body: &[Node<'_>]) -> Option<Rows> {
    let mut used: HashSet<String> = TYPES.iter().map(|s| (*s).to_owned()).collect();
    let mut listener = false;
    let mut message = false;
    let mut rows = Vec::new();
    let mut commands = HashSet::new();
    for (i, node) in body.iter().enumerate() {
        if i == 0 && docstring(node) {
            continue;
        }
        if kind(node, "Import") || kind(node, "ImportFrom") {
            let module = if kind(node, "ImportFrom") {
                if node.getattr("level").ok()?.extract::<u32>().ok()? != 0 {
                    return None;
                }
                Some(attr(node, "module")?)
            } else {
                None
            };
            for alias in kids(node, "names")? {
                let name = attr(&alias, "name")?;
                if !allowed_import(module.as_deref(), &name)
                    || !none(&alias, "asname")
                    || !used.insert(name.clone())
                {
                    return None;
                }
                listener |= module.as_deref() == Some("pagermaid.listener") && name == "listener";
                message |= module.as_deref() == Some("pagermaid.enums") && name == "Message";
            }
            continue;
        }
        if kind(node, "Assign") {
            let target = one(node, "targets")?;
            let name = attr(&target, "id")?;
            if !kind(&target, "Name")
                || name.starts_with("__")
                || !used.insert(name)
                || !literal(&node.getattr("value").ok()?)
            {
                return None;
            }
            continue;
        }
        if !kind(node, "FunctionDef") && !kind(node, "AsyncFunctionDef") {
            return None;
        }
        let name = attr(node, "name")?;
        if name.starts_with("__") || !used.insert(name) || !optional_empty(node, "type_params") {
            return None;
        }
        let args = node.getattr("args").ok()?;
        for key in ["posonlyargs", "args", "kwonlyargs"] {
            for arg in kids(&args, key)? {
                if !none(&arg, "annotation")
                    && !annotation(&arg.getattr("annotation").ok()?, message)
                {
                    return None;
                }
            }
        }
        for key in ["vararg", "kwarg"] {
            let arg = args.getattr(key).ok()?;
            if !arg.is_none()
                && !none(&arg, "annotation")
                && !annotation(&arg.getattr("annotation").ok()?, message)
            {
                return None;
            }
        }
        if !none(node, "returns") && !annotation(&node.getattr("returns").ok()?, message) {
            return None;
        }
        for key in ["defaults", "kw_defaults"] {
            if kids(&args, key)?
                .iter()
                .any(|value| !value.is_none() && !literal(value))
            {
                return None;
            }
        }
        if empty(node, "decorator_list") {
            continue;
        }
        if !listener || !kind(node, "AsyncFunctionDef") {
            return None;
        }
        single_arg(node)?;
        let (command, edited) = decorator(node, true)?;
        append(&mut rows, &mut commands, command, edited)?;
    }
    (!rows.is_empty()).then_some(rows)
}

pub(crate) fn classify(
    py: Python<'_>,
    source: &[u8],
    never_dispatched: bool,
) -> PyResult<Option<Rows>> {
    if source.len() > 128 * 1024 {
        return Ok(None);
    }
    let tree = match py
        .import("ast")?
        .call_method1("parse", (PyBytes::new(py, source),))
    {
        Ok(tree) => tree,
        Err(err)
            if err.is_instance_of::<pyo3::exceptions::PySyntaxError>(py)
                || err.is_instance_of::<pyo3::exceptions::PyValueError>(py)
                || err.is_instance_of::<pyo3::exceptions::PyRecursionError>(py) =>
        {
            return Ok(None)
        }
        Err(err) => return Err(err),
    };
    let Some(body) = kids(&tree, "body") else {
        return Ok(None);
    };
    let passive = (source.len() <= 64 * 1024)
        .then(|| passive(&body))
        .flatten();
    Ok(passive.or_else(|| never_dispatched.then(|| pristine(&body)).flatten()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifetime_passive_bounded_resource_grammar() {
        Python::with_gil(|py| {
            let header="from pagermaid.listener import listener\nfrom time import monotonic_ns\n@listener(command='probe')\nasync def probe(message):\n";
            let good=format!("{header} with open('calls','a') as file: print('probe',monotonic_ns(),file=file)\n");
            assert!(classify(py, good.as_bytes(), false).unwrap().is_some());
            for body in [
                " with open(message.text,'a') as file: print('probe',file=file)\n",
                " with open('calls','a') as file: return file\n",
                " with open('calls','a') as file: await message.edit('result')\n",
                " with open('calls','a') as file: print(lambda: file,file=file)\n",
                " with open('calls','a') as file: print(file,file=file)\n",
                " with open('calls','a') as print: print('probe',file=print)\n",
                " with open('calls','a') as file: print('probe',file=message)\n",
            ] {
                let source = format!("{header}{body}");
                assert!(
                    classify(py, source.as_bytes(), false).unwrap().is_none(),
                    "{body}"
                );
            }
        });
    }

    #[test]
    fn classify_both_tiers_without_executing_source() {
        Python::with_gil(|py| {
            let simple = b"from pagermaid.listener import listener\n@listener(command='p')\nasync def p(message): await message.edit('ok')\n";
            assert_eq!(classify(py, simple, false).unwrap().unwrap().len(), 2);
            let pristine = b"import asyncio\nfrom pagermaid.listener import listener\nfrom pagermaid.enums import Message\nLIMIT=100\ndef helper(n:int)->int|None:return n\n@listener(command='p', ignore_edited=True)\nasync def p(message: Message): await asyncio.sleep(1)\n";
            assert_eq!(
                classify(py, pristine, true).unwrap().unwrap(),
                [("p".to_owned(), "message".to_owned())]
            );
            assert!(classify(py, pristine, false).unwrap().is_none());
            for suffix in [
                "from arbitrary import effect\n",
                "x = factory()\n",
                "from pagermaid.listener import raw_listener\n",
                "from telethon import events\n",
                "from telethon.tl.types import *\n",
                "def effect(x: factory()): pass\n",
                "def effect(x=factory()): pass\n",
                "int = 1\n",
                "@factory\ndef effect(): pass\n",
                "@listener(command='other', outgoing=False)\nasync def other(message): pass\n",
                "@listener(command='other', pattern=factory())\nasync def other(message): pass\n",
                "async def malformed(\n",
            ] {
                let mut source = pristine.to_vec();
                source.extend(suffix.as_bytes());
                assert!(classify(py, &source, true).unwrap().is_none(), "{suffix}");
            }
        });
    }
    #[test]
    #[ignore = "requires an original plugin archive unpacked as read-only source fixtures; never executes them"]
    fn archive_source_shape_coverage() {
        let directory = std::env::var_os("RUSTMAID_UNLOAD_SOURCE_FIXTURES")
            .expect("directory of version-pinned source fixture subdirs");
        Python::with_gil(|py| {
            let mut eligible = Vec::new();
            let mut checked = 0;
            for item in std::fs::read_dir(directory).unwrap() {
                let item = item.unwrap();
                let file = item.path().join("main.py");
                if !file.is_file() {
                    continue;
                }
                checked += 1;
                let source = std::fs::read(file).unwrap();
                if classify(py, &source, true).unwrap().is_some() {
                    eligible.push(item.file_name().into_string().unwrap());
                }
                assert!(classify(py, &source, false).unwrap().is_none());
            }
            assert_eq!(checked, 28, "use the complete pinned archive ad8a64c");
            eligible.sort();
            assert_eq!(eligible, ["atadmin", "dd", "getdel", "info"]);
        });
    }
}
