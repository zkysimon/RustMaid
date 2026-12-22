"""Shared inputs for the two historical command classes and the plugin-scoped facade."""
async def observe(CommandHandler, commands, listeners, modify, client):
    import inspect
    from functools import partial
    from types import MappingProxyType, SimpleNamespace
    from unittest import TestCase

    check = TestCase()
    events = []
    message = SimpleNamespace(client=object())
    C = CommandHandler
    names = ("__init__", "__call__", "func", "get_handler", "handler", "set_handler", "sub_command")
    def raw(*args, **kwargs):
        return args, kwargs

    handler = C(func=raw, command="parent")
    methods = {}
    for name in names:
        method = getattr(C, name)
        bound = getattr(handler, name)
        assert inspect.isfunction(inspect.getattr_static(C, name)) and inspect.ismethod(bound)
        assert bound.__func__ is method and bound.__self__ is handler
        assert inspect.iscoroutinefunction(method) == (name == "handler")
        assert inspect.signature(method) == inspect.signature(method, follow_wrapped=False), name
        methods[name] = str(inspect.signature(method))

    assert C.func(self=handler) is raw and C.get_handler(self=handler) is None
    assert C.__call__(self=handler, number=2) == ((), {"number": 2})
    assert handler(4, instance=3, args=None) == ((4,), {"instance": 3, "args": None})
    assert C(func=partial(pow, 2), command=None)(3) == 8
    assert C(len, None)([1, 2]) == 2
    assert C(42, None).func() == 42
    assert C.set_handler(self=handler, handler=raw) is None
    assert handler.get_handler() is raw
    assert C.__init__(self=handler, command="updated", func=raw) is None
    assert handler.get_handler() is None
    for call in (lambda: C(raw), lambda: C(raw, command=None, bogus=True),
                 lambda: handler.func(1), lambda: C.get_handler(handler, self=handler),
                 lambda: handler.set_handler(), lambda: handler.sub_command("extra")):
        with check.assertRaises(TypeError):
            call()

    class Derived(C):
        def __init__(self, marker):
            super().__init__(raw, marker)
        def func(self):
            return lambda *args, **kwargs: "override"
    assert Derived("derived")() == "override"
    assert C.func(self=Derived(None)) is raw

    public = C(raw, None)
    with check.assertRaisesRegex(ValueError, "without a command"):
        public.sub_command()
    C.__init__(public, raw, "parent")
    with check.assertRaisesRegex(ValueError, "without init"):
        public.sub_command()

    def native(*args):
        pass
    public.set_handler(native)
    captured = []
    saved = listeners.listener
    def registrar(**options):
        return lambda f: captured.append((options, f)) or f
    listeners.listener = registrar
    try:
        decorate = C.sub_command(self=public, command="child", allow_parent=True)
        duplicate = public.sub_command(__parent_command="duplicate")
        assert inspect.isfunction(decorate) and not captured
        assert getattr(native, "_ignore_sub_commands", False) is modify
        public._pgp_command__ = "changed"
        assert decorate(func=raw) is raw
        assert captured == [({"command": "child", "allow_parent": True, "__parent_command": "changed"}, raw)]
        with check.assertRaises(TypeError):
            duplicate(raw)
    finally:
        listeners.listener = saved
    assert public.set_handler(None) is None and public.get_handler() is None

    def pending(instance):
        if modify:
            return C.handler(self=instance, context=message)
        return C.handler(self=instance, client=client, message=message)

    for bad in (lambda: public.handler(), lambda: public.handler(message=message),
                lambda: C.handler(self=public, bogus=message),
                lambda: public.handler(client, message, message)):
        with check.assertRaises(TypeError):
            result = bad()
            if inspect.iscoroutine(result):
                result.close()

    class Message:
        pass
    async def injected(bot, message: Message, unknown=123):
        assert bot is client and message is event and unknown is None
        events.append("injected")
        return 19
    event = message
    public = C(injected, None)
    assert await pending(public) is None
    assert events == ["injected"]

    # A failed signature inspection uses the function's real positional arity.
    async def zero():
        events.append("zero")
        return 11
    async def one(value):
        assert value is message
        events.append("one")
    async def two(first, second):
        assert first is (message.client if modify else client) and second is message
        events.append("two")
    async def three(a, b, c):
        raise AssertionError("historical fallback skips unsupported arities")
    for f in (zero, one, two, three):
        f.__signature__ = object()
        assert await pending(C(f, "direct")) is None
    assert events == ["injected", "zero", "one", "two"]

    class Failure(Exception):
        pass
    error = Failure()
    async def broken():
        raise error
    with check.assertRaises(Failure) as raised:
        await pending(C(broken, None))
    assert raised.exception is error
    with check.assertRaises(TypeError):
        await pending(C(lambda: 123, None))

    original = commands.inject
    payload = object()
    async def replacement(*, value):
        assert value is payload
        events.append("replacement")
        return 23
    def inject(m, f):
        assert m is message and f is replacement
        events.append("late inject")
        return MappingProxyType({"value": payload})

    public = C(broken, None)
    work = pending(public)
    assert inspect.iscoroutine(work)
    public._pgp_func__ = replacement
    commands.inject = inject
    try:
        assert await work is None
    finally:
        commands.inject = original
    assert events[-2:] == ["late inject", "replacement"]
    assert str(inspect.signature(public)) == "(*args, **kwargs)"
    return {"methods": methods, "events": events, "modify_marker": bool(getattr(native, "_ignore_sub_commands", False))}

