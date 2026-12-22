use std::{ffi::CStr, path::PathBuf, sync::Mutex};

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

// Tests share one interpreter and temporarily patch its import table/environment.
fn exercise(case: &CStr) -> PyResult<()> {
    static INTERPRETER: Mutex<()> = Mutex::new(());
    let _guard = INTERPRETER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Python::with_gil(|py| {
        let scope = PyDict::new(py);
        scope.set_item("build_view", wrap_pyfunction!(build_view, py)?)?;
        py.run(
            pyo3::ffi::c_str!(
                r#"
import asyncio
import inspect
import json
import os
import sys
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

loop = asyncio.new_event_loop()
asyncio.set_event_loop(loop)

class Posts:
    def __init__(self):
        self.calls = []
        self.failure = None

    async def post(self, url, *, data, timeout):
        self.calls.append((url, data, timeout))
        await asyncio.sleep(0)
        if self.failure:
            raise self.failure
        return object()

    def records(self, path):
        return [json.loads(form['data']) for url, form, timeout in self.calls
                if url.endswith('/' + path)]

class Tasks:
    def __init__(self):
        self.scheduled = []

    def create_task(self, pending):
        task = loop.create_task(pending)
        self.scheduled.append(task)
        return task

    async def drain(self):
        tasks, self.scheduled = self.scheduled, []
        await asyncio.gather(*tasks)

PROJECT = 'local-fixture-project'
DSN = 'https://example@errors.invalid/1'
OPT_IN = f'allow_analytic: true\nerror_report: true\nmixpanel_api: {PROJECT}\nsentry_api: {DSN}\n'

@contextmanager
def worker(config=None, order=('pyro', 'modify'), env=None):
    with TemporaryDirectory() as tmp, patch.dict(os.environ):
        for key in ('MIXPANEL_API','SENTRY_API','PGM_ALLOW_ANALYTIC','PGM_ERROR_REPORT',
                    'STRING_SESSION','API_ID','API_HASH'):
            os.environ.pop(key, None)
        os.environ.update(env or {})
        root = Path(tmp)
        if config is not None:
            (root / 'data').mkdir()
            (root / 'data' / 'config.yml').write_text(config, encoding='utf-8')
        shared = {}
        bridge = Mock()
        tasks = Tasks()
        for dialect in order:
            bot = AsyncMock()
            bot.me = None
            bot.get_me.return_value = SimpleNamespace(
                id=73, first_name='Fixture', username='local',
                **({'is_premium': None} if dialect == 'pyro' else {'premium': True}))
            bot.loop = tasks
            setattr(bridge, dialect, bot)
        # Sockets never carry test traffic. Both SDK request paths below use
        # local fakes even when all configuration gates are explicitly open.
        with patch('socket.socket.connect', side_effect=AssertionError('external connection')):
            views = {d: build_view(root, bridge, d, shared) for d in order}
            try:
                yield views, bridge, shared, tasks
            finally:
                if tasks.scheduled:
                    loop.run_until_complete(tasks.drain())
                loop.run_until_complete(shared['client'].aclose())
                shared['sqlite'].close()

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
fn requires_an_explicit_flag_and_project_even_for_direct_calls() -> PyResult<()> {
    exercise(pyo3::ffi::c_str!(
        r#"
fake_sdk = Mock()
with patch.dict(sys.modules, {'sentry_sdk': fake_sdk}):
    for config, env in [
        (None, {}),
        (None, {'MIXPANEL_API': PROJECT, 'SENTRY_API': DSN}),
        ('allow_analytic: true\nerror_report: true', {}),
        (f'mixpanel_api: {PROJECT}\nsentry_api: {DSN}', {}),
        (OPT_IN, {'PGM_ALLOW_ANALYTIC': 'no', 'PGM_ERROR_REPORT': 'invalid'}),
    ]:
        with worker(config, env=env) as (views, bridge, shared, tasks):
            for dialect, view in views.items():
                mix, sentry = imported(view)
                post = Posts()
                bot = getattr(bridge, dialect)
                for client in (mix.mp, mix.Mixpanel(PROJECT)):
                    client._request = post
                    assert loop.run_until_complete(client.api_call('events', '{}')) is None
                    assert loop.run_until_complete(client.track('1', 'test', {})) is None
                    assert loop.run_until_complete(client.people_set('1', {})) is None
                    assert not client.is_people_set
                loop.run_until_complete(mix.set_people(bot))
                loop.run_until_complete(mix.mixpanel_report(bot, None, 'hello', None))
                loop.run_until_complete(sentry.sentry_init_id(bot))
                loop.run_until_complete(sentry.sentry_report(None, 'hello', RuntimeError('private')))
                assert not post.calls and not tasks.scheduled
                bot.get_me.assert_not_awaited()
            assert not view['pagermaid.static'].hook_functions['command_post']
    fake_sdk.Client.assert_not_called()
with worker(None, env={'PGM_ALLOW_ANALYTIC': 'yes', 'MIXPANEL_API': PROJECT}) as (views, *rest):
    mix, _ = imported(views['pyro'])
    mix.mp._request = Posts()
    loop.run_until_complete(mix.mp.track('1', 'test', {}))
    assert len(mix.mp._request.records('track')) == 1
"#
    ))
}

#[test]
fn both_dialects_share_profiles_and_preserve_the_mixpanel_wire_protocol() -> PyResult<()> {
    exercise(pyo3::ffi::c_str!(
        r#"
import pyrogram.raw as pyro
import telethon.tl as tele

for order in [('pyro', 'modify'), ('modify', 'pyro')]:
    with worker(OPT_IN, order) as (views, bridge, shared, tasks):
        first, _ = imported(views[order[0]])
        assert first.mp is imported(views[order[1]])[0].mp
        assert first.Mixpanel is imported(views[order[1]])[0].Mixpanel
        assert len(views['pyro']['pagermaid.static'].hook_functions['command_post']) == 1
        post = Posts()
        for dialect, view in views.items():
            mix, _ = imported(view)
            bot = getattr(bridge, dialect)
            assert mix.userbot is bot and mix.request is shared['client']
            assert mix.scheduler is shared['scheduler']
            assert mix.Client is view['pagermaid.enums'].Client
            assert inspect.iscoroutinefunction(mix.Mixpanel.api_call)
            assert str(inspect.signature(mix.Mixpanel)) == '(token: str)'
            assert list(inspect.signature(mix.Mixpanel.track).parameters) == ['self','distinct_id','event_name','properties']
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
            client = mix.Mixpanel(token=PROJECT)
            client._request = post
            client.api_host = 'collector.invalid'
            client._now = lambda: 123.5
            client._make_insert_id = lambda: 'insert-fixture'
            post.calls.clear()
            raw = '{ "fixture" : 1 }'
            assert loop.run_until_complete(client.api_call('unknown', raw)) is None
            assert not post.calls
            assert loop.run_until_complete(client.api_call('events', raw)) is None
            assert post.calls == [('https://collector.invalid/track', {'data':raw, 'verbose':1, 'ip':0}, 10.0)]
            assert loop.run_until_complete(client.track('81', 'fixture', {'at':stamp,'time':9,'channel':'stable'})) is None
            assert post.records('track')[-1] == {'event':'fixture','properties':{
                'distinct_id':'81','token':PROJECT,'time':9,'$insert_id':'insert-fixture',
                'mp_lib':'python','$lib_version':'4.10.0','at':'2026-02-03T04:05:06','channel':'stable'}}
            loop.run_until_complete(client.people_set('81', {'note':'private message text'}))
            assert not post.records('engage') and not client.is_people_set
            async def race():
                await asyncio.gather(client.people_set('81', {'score': 2}), client.people_set('81', {'score': 2}))
            loop.run_until_complete(race())
            assert post.records('engage') == [{'$token':PROJECT, '$time':123.5, '$distinct_id':'81', '$set':{'score':2}}]
            loop.run_until_complete(client.people_set('81', {'score':3}, force_update=True))
            assert len(post.records('engage')) == 2 and client.is_people_set
            post.failure = ConnectionError('offline')
            assert loop.run_until_complete(client.track('81','fixture', {})) is None
            post.failure = None
            post.calls.clear()
            for key in ('password','session_string','caption','text','authorization','api_hash'):
                loop.run_until_complete(client.api_call('events', json.dumps({'x':[ {key:'private'} ]})))
            loop.run_until_complete(client.track('81', 'fixture', {'misc':['private message content']}))
            loop.run_until_complete(client.people_set('81', {'misc':'a' * 300}, force_update=True))
            loop.run_until_complete(client.api_call('events', '["private content"]'))
            loop.run_until_complete(client.api_call('events', '{"x":{"session_string":"private"},"x":42}'))
            loop.run_until_complete(client.track('81','fixture', {'token':'different-project'}))
            assert not post.calls

            mix.mp._request = post
            mix.mp.is_people_set = False
            loop.run_until_complete(mix.mixpanel_init_id(bot))
            assert len(tasks.scheduled) == 1
            loop.run_until_complete(tasks.drain())
            assert bot.me is bot.get_me.return_value
            bot.get_me.assert_awaited_once()
            assert post.records('engage')[0]['$set'] == {
                '$first_name':'Fixture', 'username':'local', 'is_premium':None if dialect=='pyro' else True}
            msg = SimpleNamespace(**({'sender_chat':SimpleNamespace(id=-7), 'from_user':SimpleNamespace(id=9), 'outgoing':True}
                                  if dialect=='pyro' else {'sender_id':-7, 'out':True}))
            msg.text = 'private message content'
            msg.parameter = ['secret argument']
            loop.run_until_complete(mix.mixpanel_report(bot, msg, 'book', 'list'))
            loop.run_until_complete(tasks.drain())
            event = post.records('track')[-1]
            assert event['event'] == 'Function book'
            assert event['properties']['distinct_id'] == '73'
            assert event['properties']['command'] == 'book' and event['properties']['sub_command'] == 'list'
            assert event['properties']['bot_id'] == 73
            assert 'private message' not in str(post.calls) and 'secret argument' not in str(post.calls)

            sdk = pyro if dialect=='pyro' else tele
            assert mix.GetSponsoredMessages is pyro.functions.messages.GetSponsoredMessages
            assert mix.InputPeerChannel is sdk.types.InputPeerChannel
            assert mix.SponsoredMessagesEmpty is sdk.types.messages.SponsoredMessagesEmpty
            peer = mix.InputPeerChannel(channel_id=3, access_hash=0)
            # None of the view/click/drop-in entry points consult the bot or scheduler.
            assert loop.run_until_complete(mix.read_sponsored(bot, peer, b'id')) is False
            assert loop.run_until_complete(mix.click_sponsored(bot, peer, b'id')) is False
            assert loop.run_until_complete(mix.log_sponsored_clicked_one('fixture')) is None
            assert loop.run_until_complete(mix.log_sponsored_clicked()) is None
            assert mix.add_log_sponsored_clicked_task() is None
            bot.assert_not_awaited()
            bot.invoke.assert_not_awaited()
            invoke = bot.invoke if dialect=='pyro' else bot
            invoke.return_value = mix.SponsoredMessagesEmpty()
            assert loop.run_until_complete(mix.get_sponsored(bot, peer)) is invoke.return_value
            query, = invoke.await_args.args
            expected = (pyro.functions.messages.GetSponsoredMessages if dialect=='pyro'
                        else tele.functions.messages.GetSponsoredMessagesRequest)
            assert type(query) is expected and query.peer is peer

        # Exercise the hook runner with another plugin scope and the other
        # dialect's message. Building a scope must not multiply the callbacks.
        again = build_view(view['pagermaid.config'].DATA_PATH.parent, bridge, order[0], shared)
        assert again['pagermaid.modules.mixpanel'] is first
        post.calls.clear()
        hook = again['pagermaid.hook'].HookRunner.command_post
        message = SimpleNamespace(sender_id=-7, out=False, text='private content')
        loop.run_until_complete(hook(message, 'status', None))
        loop.run_until_complete(tasks.drain())
        event, = post.records('track')
        assert event['properties']['distinct_id'] == '-7'
        assert 'sub_command' not in event['properties']
        first.Config.ALLOW_ANALYTIC = False
        loop.run_until_complete(hook(message, 'status', None))
        loop.run_until_complete(tasks.drain())
        assert len(post.calls) == 1
"#
    ))
}

#[test]
fn sentry_is_optional_and_sends_only_error_metadata() -> PyResult<()> {
    exercise(pyo3::ffi::c_str!(
        r#"
with patch.dict(sys.modules, {'sentry_sdk': None}), worker(OPT_IN) as (views, bridge, shared, tasks):
    _, sentry = imported(views['pyro'])
    loop.run_until_complete(sentry.sentry_init_id(bridge.pyro))
    bridge.pyro.get_me.assert_not_awaited()
    loop.run_until_complete(sentry.sentry_report(None, None, ValueError('private')))

class RecordingClient:
    def __init__(self, **options):
        clients.append(self)
        self.options = options
        self.messages = []
        self.closed = False
    def close(self, timeout):
        assert timeout == 2.0
        self.closed = True
    def capture_event(self, event):
        assert 'private' not in repr(event)
        enriched = dict(event, event_id='1'*32, server_name='private host',
                        breadcrumbs={'values':[{'message':'private log'}]},
                        request={'headers':{'Authorization':'private'}},
                        extra={'session':'private'}, message='private payload')
        enriched['exception']['values'][0].update(value='private exception',stacktrace={'frames':['private']})
        public = self.options['before_send'](enriched, {})
        if public is not None:
            self.messages.append(public)

import pyrogram.errors
import telethon.errors
clients = []
with patch.dict(sys.modules, {'sentry_sdk': SimpleNamespace(Client=RecordingClient)}), worker(OPT_IN) as (views, bridge, shared, tasks):
    _, sentry = imported(views['pyro'])
    assert not clients
    _, modify = imported(views['modify'])
    assert sentry.UsernameInvalid is pyrogram.errors.UsernameInvalid
    assert modify.UsernameInvalidError is telethon.errors.UsernameInvalidError
    assert modify.UnauthorizedError is telethon.errors.UnauthorizedError
    assert modify.sentry_report is sentry.sentry_report
    assert inspect.iscoroutinefunction(sentry.sentry_report)
    assert list(inspect.signature(sentry.sentry_report).parameters) == ['message','command','exc_info','_']
    times = [60.]
    sentry.time = lambda: times[0]
    sentry.sentry_sdk_report_time = 0.
    for dialect, view in views.items():
        bot = getattr(bridge, dialect)
        _, module = imported(view)
        loop.run_until_complete(module.sentry_init_id(bot))
        bot.get_me.assert_awaited_once()
        client, = clients
        options = client.options
        assert options['dsn'] == DSN and not options['default_integrations']
        assert not options['send_default_pii'] and not options['auto_session_tracking']
        msg = SimpleNamespace(**({'sender_chat':None,'from_user':SimpleNamespace(id=12),'chat':SimpleNamespace(id=-33)}
                              if dialect=='pyro' else {'sender_id':12,'chat_id':-33}))
        msg.text = 'private text'
        exc = ValueError('private password')
        info = (type(exc), exc, None)
        loop.run_until_complete(module.sentry_report(msg, 'ping', info, exc_format='private traceback'))
        event = client.messages[-1]
        assert event['exception'] == {'values':[{'type':'ValueError'}]}
        assert event['user'] == {'id':'73'}
        assert event['contexts'] == {'Target':{'ChatID':'-33','UserID':'12'}}
        assert event['tags'] == {'com':'ping'} and event['event_id'] == '1'*32
        assert 'private' not in repr(event)
        count = len(client.messages)
        loop.run_until_complete(module.sentry_report(msg, 'ping', exc))
        assert len(client.messages) == count
        times[0] += 31.
        assert module.sentry_before_send({}, {'attachments':[b'private']}) is None
        expired = (pyrogram.errors.SessionRevoked() if dialect=='pyro'
                   else telethon.errors.SessionRevokedError(request=None))
        with patch.object(module.SessionFileManager, 'safe_remove_session', side_effect=AssertionError('removed session')):
            assert module.sentry_before_send({}, {'exc_info':(type(expired),expired,None)}) is None
            loop.run_until_complete(module.sentry_report(msg, None, expired))
        assert len(client.messages) == count
        assert modify.sentry_sdk_report_time == sentry.sentry_sdk_report_time
    loop.run_until_complete(sentry._close_sentry())
    assert client.closed
"#
    ))
}
