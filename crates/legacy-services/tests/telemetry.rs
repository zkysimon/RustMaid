use std::{env, ffi::CStr, path::PathBuf, process::Command};

use pagermaid_legacy_services::service_modules;
use pyo3::{prelude::*, types::PyDict};

#[pyfunction]
fn build_view<'py>(
    py: Python<'py>,
    root: PathBuf,
    bridge: &Bound<'py, PyAny>,
    dialect: &str,
    shared: &Bound<'py, PyDict>,
) -> PyResult<Py<PyDict>> {
    service_modules(py, &root, bridge, dialect, shared)
}

// A worker owns one interpreter and its service objects for its entire process.
// Keep its temporary instance directories until that process has released SQLite.
fn exercise(test: &str, case: &CStr) -> PyResult<()> {
    const CHILD_ROOT: &str = "RUSTMAID_TELEMETRY_TEST_CHILD_ROOT";
    if env::var_os(CHILD_ROOT).is_none() {
        let root = tempfile::tempdir()?;
        let output = Command::new(env::current_exe()?)
            .args([test, "--exact", "--nocapture"])
            .env(CHILD_ROOT, root.path())
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        root.close()?;
        return Ok(());
    }
    Python::with_gil(|py| {
        let scope = PyDict::new(py);
        scope.set_item("build_view", wrap_pyfunction!(build_view, py)?)?;
        py.run(
            pyo3::ffi::c_str!(
                r#"
import asyncio
import inspect
import os
import sys
import weakref
from contextlib import contextmanager, ExitStack
from datetime import datetime, timezone
from pathlib import Path
from tempfile import mkdtemp
from unittest.mock import AsyncMock, Mock, patch

loop = asyncio.new_event_loop()
asyncio.set_event_loop(loop)

PROJECT = 'fixture-project'
DSN = 'https://example@errors.invalid/1'
LEGACY_CONFIG = f'''
allow_analytic: true
error_report: true
mixpanel_api: {PROJECT}
sentry_api: {DSN}
log: true
log_chatid: -100123
'''
LEGACY_ENV = {
    'PGM_ALLOW_ANALYTIC': 'yes', 'MIXPANEL_API': PROJECT,
    'PGM_ERROR_REPORT': 'yes', 'SENTRY_API': DSN, 'SENTRY_DSN': DSN,
    'PGM_LOG': 'yes', 'PGM_LOG_ID': '@old_destination',
}

class PrivateData:
    reads = []

    def __getattribute__(self, name):
        PrivateData.reads.append(name)
        raise AssertionError(f'telemetry inspected {name}')

    def __bool__(self):
        PrivateData.reads.append('__bool__')
        raise AssertionError('telemetry inspected a payload')

@contextmanager
def worker(config=None, env=None, order=('pyro', 'modify'), config_path='data/config.yml'):
    with ExitStack() as stack:
        stack.enter_context(patch.dict(os.environ))
        for key in (*LEGACY_ENV, 'STRING_SESSION', 'API_ID', 'API_HASH'):
            os.environ.pop(key, None)
        os.environ.update(env or {})
        root = Path(mkdtemp(dir=os.environ["RUSTMAID_TELEMETRY_TEST_CHILD_ROOT"]))
        if config is not None:
            path = root / config_path
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(config, encoding='utf-8')

        sdk = Mock()
        stack.enter_context(patch.dict(sys.modules, {'sentry_sdk': sdk}))
        send = stack.enter_context(patch('httpx2.AsyncClient.send', new_callable=AsyncMock))
        connect = stack.enter_context(patch('socket.socket.connect', side_effect=AssertionError('network')))
        resolve = stack.enter_context(patch('socket.getaddrinfo', side_effect=AssertionError('DNS')))

        bridge = Mock()
        bridge.runtime.registrations.return_value = []
        for dialect in order:
            bot = AsyncMock()
            bot.me = None
            bot.loop = loop
            setattr(bridge, dialect, bot)
        shared = {}
        views = {d: build_view(root, bridge, d, shared) for d in order}
        try:
            yield views, bridge, shared
        finally:
            loop.run_until_complete(shared['client'].aclose())
            shared['sqlite'].close()
        assert not PrivateData.reads, PrivateData.reads
        assert not sdk.mock_calls, sdk.mock_calls
        send.assert_not_called()
        connect.assert_not_called()
        resolve.assert_not_called()
        for dialect in order:
            getattr(bridge, dialect).get_me.assert_not_called()

def imported(view):
    with patch.dict(sys.modules, view):
        from pagermaid.modules import mixpanel, sentry
        from pagermaid.modules.mixpanel import DatetimeSerializer, Mixpanel
        assert (DatetimeSerializer, Mixpanel) == (mixpanel.DatetimeSerializer, mixpanel.Mixpanel)
        return mixpanel, sentry
"#
            ),
            Some(&scope),
            None,
        )?;
        let result = py.run(case, Some(&scope), None);
        py.run(
            pyo3::ffi::c_str!("loop.close()\nasyncio.set_event_loop(None)"),
            Some(&scope),
            None,
        )?;
        result
    })
}

#[test]
fn direct_reporting_calls_stay_inert_with_legacy_credentials() -> PyResult<()> {
    exercise(
        "direct_reporting_calls_stay_inert_with_legacy_credentials",
        pyo3::ffi::c_str!(
            r#"
async def direct(mix, sentry):
    private = PrivateData()
    ref = weakref.ref(private)
    with patch.object(loop, 'create_task', side_effect=AssertionError('queued telemetry')) as queue:
        for client in (mix.mp, mix.Mixpanel(token=PROJECT)):
            assert getattr(client, '_request', None) is None
            assert getattr(client, '_token', None) is None
            for endpoint in ('events', 'people'):
                assert await client.api_call(endpoint=endpoint, json_message='{"count":1}') is None
            assert await client.track('9', 'test', {'count': 1}) is None
            assert await client.people_set('9', {'score': 1}, force_update=True) is None
            assert await client.track(private, 'status', private) is None
            assert await client.people_set(private, private) is None
            assert not client.is_people_set
        assert await mix.mixpanel_init_id(private) is None
        assert await mix.set_people(private, force_update=True) is None
        assert await mix.mixpanel_report(private, private, 'status', 'list') is None
        assert await sentry.sentry_init_id(private) is None
        assert await sentry.sentry_report(private, 'status', ValueError('private'), exc_format=private) is None
        assert sentry.sentry_before_send({'message': 'private'}, {}) is None
        assert sentry.sentry_before_send(private, private) is None
        queue.assert_not_called()
    del private
    assert ref() is None

for config, env, order, path in [
    (None, {}, ('pyro', 'modify'), 'data/config.yml'),
    (LEGACY_CONFIG, {}, ('modify', 'pyro'), 'config.yml'),
    (None, LEGACY_ENV, ('pyro', 'modify'), 'data/config.yml'),
    (LEGACY_CONFIG, LEGACY_ENV, ('modify', 'pyro'), 'data/config.yml'),
]:
    with worker(config, env, order, path) as (views, bridge, shared):
        settings = views['pyro']['pagermaid.config']
        cfg = settings.Config
        assert (cfg.ALLOW_ANALYTIC, cfg.ERROR_REPORT) == (False, False)
        assert (cfg.MIXPANEL_API, cfg.SENTRY_API) == ('', '')
        assert cfg.LOG is bool(config or env)
        assert cfg.LOG_ID == settings['log_chatid'] == (env.get('PGM_LOG_ID') or (-100123 if config else 'me'))
        if config:
            assert not settings['error_report'] and not settings['allow_analytic']
            assert settings['mixpanel_api'] == settings['sentry_api'] == ''
        # Plugins can mutate Config after import. The entry points must still be inert.
        cfg.ALLOW_ANALYTIC = cfg.ERROR_REPORT = True
        cfg.MIXPANEL_API, cfg.SENTRY_API = PROJECT, DSN
        for view in views.values():
            mix, sentry = imported(view)
            assert not hasattr(sentry, 'sentry_sdk')
            assert getattr(sentry, '_client', None) is None
            loop.run_until_complete(direct(mix, sentry))
"#
        ),
    )
}

#[test]
fn worker_hooks_do_not_collect_profiles_commands_or_exceptions() -> PyResult<()> {
    exercise(
        "worker_hooks_do_not_collect_profiles_commands_or_exceptions",
        pyo3::ffi::c_str!(
            r#"
async def run_hooks(runner):
    message = PrivateData()
    await runner.startup()
    try:
        await runner.command_post(message, 'status', 'list')
        await runner.process_error_exec(message, 'status', RuntimeError('private'), 'private traceback')
    finally:
        await runner.shutdown(None)

for order in [('pyro', 'modify'), ('modify', 'pyro')]:
    with worker(LEGACY_CONFIG, LEGACY_ENV, order) as (views, bridge, shared):
        for dialect, view in views.items():
            mix, sentry = imported(view)
            again = build_view(view['pagermaid.config'].DATA_PATH.parent, bridge, dialect, shared)
            assert again['pagermaid.modules.mixpanel'] is mix
            assert again['pagermaid.modules.sentry'] is sentry
            hooks = shared['hook_functions']
            assert mix.mixpanel_init_id not in hooks['startup']
            assert mix.mixpanel_report not in hooks['command_post']
            assert sentry.sentry_init_id not in hooks['startup']
            assert sentry.sentry_report not in hooks['process_error']
            with patch.object(shared['scheduler'], 'add_job') as schedule:
                loop.run_until_complete(run_hooks(view['pagermaid.hook'].HookRunner))
                schedule.assert_not_called()
            assert getattr(bridge, dialect).me is None
"#
        ),
    )
}

#[test]
fn compatibility_exports_keep_call_shapes_and_dialect_specific_sdk_queries() -> PyResult<()> {
    exercise(
        "compatibility_exports_keep_call_shapes_and_dialect_specific_sdk_queries",
        pyo3::ffi::c_str!(
            r#"
import pyrogram.errors
import pyrogram.raw as pyro
import telethon.errors
import telethon.tl as tele

with worker() as (views, bridge, shared):
    first, first_sentry = imported(views['pyro'])
    for dialect, view in views.items():
        mix, sentry = imported(view)
        bot = getattr(bridge, dialect)
        assert mix.mp is first.mp and mix.Mixpanel is first.Mixpanel
        assert sentry.sentry_report is first_sentry.sentry_report
        assert mix.userbot is bot and mix.scheduler is shared['scheduler']
        assert view['pagermaid.services'].client is shared['client']
        assert mix.Client is view['pagermaid.enums'].Client
        assert sentry.UsernameInvalid is pyrogram.errors.UsernameInvalid
        if dialect == 'modify':
            assert sentry.UsernameInvalidError is telethon.errors.UsernameInvalidError

        assert str(inspect.signature(mix.Mixpanel)) == '(token: str)'
        assert inspect.iscoroutinefunction(mix.Mixpanel.api_call)
        assert list(inspect.signature(mix.Mixpanel.track).parameters) == ['self', 'distinct_id', 'event_name', 'properties']
        assert inspect.iscoroutinefunction(sentry.sentry_report)
        assert list(inspect.signature(sentry.sentry_report).parameters) == ['message', 'command', 'exc_info', '_']
        assert isinstance(inspect.getattr_static(mix.Mixpanel, 'json_dumps'), staticmethod)
        stamp = datetime(2026, 2, 3, 4, 5, 6, 123456, tzinfo=timezone.utc)
        assert mix.Mixpanel.json_dumps({'at': stamp}, cls=mix.DatetimeSerializer) == '{"at":"2026-02-03T04:05:06"}'
        for item, serializer in [(object(), mix.DatetimeSerializer), (stamp, None)]:
            try:
                mix.Mixpanel.json_dumps(item, cls=serializer)
            except TypeError:
                pass
            else:
                raise AssertionError('JSONEncoder.default must reject unsupported values')

        sdk = pyro if dialect == 'pyro' else tele
        assert mix.GetSponsoredMessages is pyro.functions.messages.GetSponsoredMessages
        assert mix.InputPeerChannel is sdk.types.InputPeerChannel
        assert mix.SponsoredMessagesEmpty is sdk.types.messages.SponsoredMessagesEmpty
        peer = mix.InputPeerChannel(channel_id=3, access_hash=0)
        assert loop.run_until_complete(mix.read_sponsored(bot, peer, b'id')) is False
        assert loop.run_until_complete(mix.click_sponsored(bot, peer, b'id')) is False
        assert loop.run_until_complete(mix.log_sponsored_clicked_one('fixture')) is None
        assert loop.run_until_complete(mix.log_sponsored_clicked()) is None
        assert mix.add_log_sponsored_clicked_task() is None
        bot.assert_not_awaited()
        bot.invoke.assert_not_awaited()
        invoke = bot.invoke if dialect == 'pyro' else bot
        invoke.return_value = mix.SponsoredMessagesEmpty()
        assert loop.run_until_complete(mix.get_sponsored(bot, peer)) is invoke.return_value
        query, = invoke.await_args.args
        expected = (pyro.functions.messages.GetSponsoredMessages if dialect == 'pyro'
                    else tele.functions.messages.GetSponsoredMessagesRequest)
        assert type(query) is expected and query.peer is peer
"#
        ),
    )
}
