use std::fs;

use pagermaid_legacy_facade::install;
use pyo3::{ffi::c_str, prelude::*, types::PyDict};

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn legacy_log_helpers_stay_local_in_both_dialects() -> PyResult<()> {
    let root = tempfile::tempdir()?;
    let plugins = root.path().join("plugins");
    let data = root.path().join("data");
    fs::create_dir(&plugins)?;
    fs::create_dir(&data)?;
    fs::write(data.join("config.yml"), "log: true\nlog_chatid: -98231\n")?;
    fs::write(
        data.join("plugin_dialects.json"),
        r#"{"first":"pyro","second":"modify"}"#,
    )?;
    for name in ["first", "second"] {
        fs::write(plugins.join(format!("{name}.py")), PLUGIN)?;
    }
    let file = data.join("existing.txt");
    fs::write(&file, "preserve this file")?;
    Python::with_gil(|py| -> PyResult<()> {
        let scope = PyDict::new(py);
        py.run(
            c_str!(
                r#"
import asyncio
from types import SimpleNamespace
from pyrogram import Client
from telethon import TelegramClient
from telethon.sessions import MemorySession

loop = asyncio.new_event_loop()
asyncio.set_event_loop(loop)
bridge = SimpleNamespace(
    pyro=Client("logs", api_id=1, api_hash="offline", in_memory=True, no_updates=True),
    modify=TelegramClient(MemorySession(), 1, "offline"),
)
"#
            ),
            Some(&scope),
            None,
        )?;
        let bridge = scope.get_item("bridge")?.unwrap();
        let runtime = install(py, root.path(), &bridge)?.into_bound(py);
        let issues = runtime.call_method0("issues")?;
        assert_eq!(issues.len()?, 0, "{issues}");
        let event_loop = scope.get_item("loop")?.unwrap();
        for dialect in ["pyro", "modify"] {
            let probe = bridge
                .getattr(dialect)?
                .call_method1("check_logs", (&file,))?;
            event_loop.call_method1("run_until_complete", (probe,))?;
        }
        event_loop.call_method1("run_until_complete", (runtime.call_method0("shutdown")?,))?;
        event_loop.call_method0("close")?;
        Ok(())
    })
    .inspect_err(|error| Python::with_gil(|py| error.print(py)))
}

const PLUGIN: &str = r#"
from pathlib import Path
from unittest import TestCase
from unittest.mock import AsyncMock, call, patch
import pagermaid
from pagermaid import utils
from pagermaid.config import Config
from pagermaid.utils import bot_utils

case = TestCase()
for module in (pagermaid, utils, bot_utils):
    assert not hasattr(module, "attach_report"), module
with case.assertRaises(ImportError):
    from pagermaid.utils.bot_utils import attach_report
with case.assertRaises(ImportError):
    from pagermaid.utils import attach_report
with case.assertRaises(ImportError):
    from pagermaid import attach_report

async def check_logs(filename):
    path = Path(filename)
    fake = AsyncMock()
    with patch.object(bot_utils, "bot", fake), patch.object(bot_utils.logs, "info") as local:
        with patch.object(Config, "LOG", True), patch.object(Config, "LOG_ID", "-98231"):
            assert await bot_utils.log(message="current `log`", notice=True) is None
            assert await pagermaid.log("archived `log`") is None
            assert await utils.attach_log("first attachment", -98231, path) is None
            assert await bot_utils.attach_log(plaintext="second attachment", chat_id="@external",
                                              file_name=path, reply_id=7, caption="private") is None
        assert local.call_args_list == [call('current "log"'), call('archived "log"'),
                                        call("first attachment"), call("second attachment")]
        assert not fake.mock_calls, fake.mock_calls
        assert path.read_text() == "preserve this file"

        for upload in (utils.upload_attachment, bot_utils.upload_attachment):
            assert await upload(path, "@external", 7, caption="user attachment") is True
        send = fake.send_file if pagermaid.pgm_telethon else fake.send_document
        assert send.await_count == 2
        for sent in send.await_args_list:
            assert sent.args[0] == "@external" and Path(sent.args[1]) == path
            assert sent.kwargs["caption"] == "user attachment"

pagermaid.bot.check_logs = check_logs
"#;
