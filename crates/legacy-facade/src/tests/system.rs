use super::*;

#[test]
#[ignore = "requires both pinned legacy SDKs"]
fn plugin_imports_bind_real_system_commands_in_both_dialects() {
    run(|py| {
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("plugins"))?;
        fs::create_dir(dir.path().join("data"))?;
        fs::write(
            dir.path().join("data/plugin_dialects.json"),
            r#"{"one":"pyro","two":"modify"}"#,
        )?;
        let plugin = r#"
import inspect
from pagermaid.listener import listener
from pagermaid.enums.command import CommandHandler
from pagermaid.common.system import process_exit
from pagermaid.modules.system import restart, send_log, restart_startup_hook, restart_shutdown_hook

for command in (restart, send_log):
    assert isinstance(command, CommandHandler)
    assert tuple(inspect.signature(command.func()).parameters) == ("message",)
assert tuple(inspect.signature(process_exit).parameters) == ("start", "_client", "message")
assert inspect.signature(process_exit).parameters["message"].default is None

@listener(command="system_probe")
async def probe(message):
    await restart(message=message)
    await send_log(message=message)
"#;
        for name in ["one", "two"] {
            fs::write(dir.path().join(format!("plugins/{name}.py")), plugin)?;
        }
        let clients = clients(py)?;
        let mock = py.import("unittest.mock")?;
        let wire = mock.call_method0("Mock")?;
        let rpc = mock.call_method0("AsyncMock")?;
        wire.setattr("framework", &rpc)?;
        clients.bridge.setattr("wire", &wire)?;
        let facade = install(py, dir.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&facade)?;
        assert!(issues.is_empty(), "{issues:?}");
        for (name, event) in [
            ("one", pyro_message(py, &clients, ",system_probe")?),
            ("two", modify_event(py, &clients, "-system_probe")?),
        ] {
            dispatch(
                &facade,
                &clients,
                &row(&facade, name, "message", Some("system_probe"))?,
                &event,
            )?;
        }
        let calls = rpc
            .getattr("await_args_list")?
            .try_iter()?
            .map(|c| c?.getattr("args")?.get_item(1)?.extract::<String>())
            .collect::<PyResult<Vec<_>>>()?;
        assert_eq!(calls, ["restart", "send_log", "restart", "send_log"]);
        clients.drive(facade.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}
