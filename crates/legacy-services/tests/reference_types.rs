use pagermaid_legacy_services::service_modules;
use pyo3::{prelude::*, types::PyDict};

#[test]
fn legacy_constructors_and_newtypes_obey_their_python_call_contracts() -> PyResult<()> {
    Python::with_gil(|py| {
        let root = tempfile::tempdir()?;
        let shared = PyDict::new(py);
        let bridge = py.import("unittest.mock")?.call_method0("Mock")?;
        let asyncio = py.import("asyncio")?;
        let event_loop = asyncio.call_method0("new_event_loop")?;
        asyncio.call_method1("set_event_loop", (&event_loop,))?;
        let scope = PyDict::new(py);
        let newtype = py.import("typing")?.getattr("NewType")?;
        scope.set_item("original_call", newtype.getattr("__call__")?)?;
        for dialect in ["pyro", "modify"] {
            let modules = service_modules(py, root.path(), &bridge, dialect, &shared)?;
            scope.set_item("modules", modules)?;
            scope.set_item("errors", shared.get_item("_dialog_errors")?.unwrap())?;
            py.run(
                pyo3::ffi::c_str!(
                    r#"
from inspect import signature
from typing import Any, Awaitable, Callable, ForwardRef, NewType, Union

def rejects(exception, function, *args, **kwargs):
    try:
        function(*args, **kwargs)
    except exception:
        return
    raise AssertionError(f"expected {exception.__name__} for {function}")

def constructor(cls, param):
    assert str(signature(cls)) == f"({param}: str)"
    assert str(signature(cls.__init__)) == f"(self, {param}: str)"
    assert cls.__init__.__annotations__ == {param: str}
    assert cls.__init__.__qualname__ == cls.__qualname__ + ".__init__"
    rejects(TypeError, cls)
    rejects(TypeError, cls, "one", "two")
    rejects(TypeError, cls, "duplicate", **{param: "duplicate"})
    rejects(TypeError, cls, unexpected="value")

permission = modules["pagermaid.group_manager"].Permission
constructor(permission, "name")
for raw, name, root, sub, enable in (
    ("", "", "", "", True),
    ("-", "", "", "", False),
    ("modules", "modules", "modules", "", True),
    ("-a.b.c", "a.b.c", "a", "b", False),
    ("--a..c", "-a..c", "-a", "", False),
    ("-\udcff.b", "\udcff.b", "\udcff", "b", False),
):
    item = permission(name=raw)
    assert (item.name, item.root, item.sub, item.enable, item.act) == (
        name, root, sub, enable, "access" if enable else "ejection"
    )
rejects(AttributeError, permission, None)
rejects(TypeError, permission, b"modules")

class BrokenName(str):
    def split(self, *args):
        raise LookupError("name split failed")

rejects(LookupError, permission, BrokenName("modules.item"))

marker = object()
for cls, param, message in (
    (errors.QRCodeWebError, "msg", marker),
    (errors.QRCodeWebCodeError, "code", "QR code not scanned"),
    (errors.QRCodeWebNeedPWDError, "hint", "Account needs to be verified"),
):
    constructor(cls, param)
    assert issubclass(cls, errors.QRCodeWebError)
    assert getattr(cls(None), param) is None
    for error in (cls(marker), cls(**{param: marker})):
        assert getattr(error, param) is marker
        assert error.msg == message
        assert error.args == ("QR code not scanned",)
        assert str(error) == "QR code not scanned"
        try:
            raise error
        except errors.QRCodeWebError as caught:
            assert caught is error

class OtherQR(errors.QRCodeWebError):
    def __init__(self, message):
        self.forwarded = message
        super().__init__(message)

class Combined(errors.QRCodeWebNeedPWDError, OtherQR):
    pass

assert Combined(hint=marker).forwarded == "Account needs to be verified"

command = modules["pagermaid.enums.command"]
assert NewType.__call__ is original_call
handler = ForwardRef("CommandHandler")
func = command.CommandHandlerFunc
decorator = command.CommandHandlerDecorator
if "previous_aliases" in globals():
    assert previous_aliases[0] is func and previous_aliases[1] is decorator
previous_aliases = (func, decorator)
for alias, name, supertype in (
    (func, "CommandHandlerFunc", Callable[[Any, Any], Awaitable[Any]]),
    (decorator, "CommandHandlerDecorator", Callable[[Union[handler, func]], handler]),
):
    assert isinstance(alias, NewType)
    assert alias.__name__ == alias.__qualname__ == name
    assert alias.__module__ == "pagermaid.enums.command"
    assert alias.__supertype__ == supertype
    assert str(signature(alias)) == "(x, /)"
    assert alias(marker) is marker
    rejects(TypeError, alias, x=marker)
    rejects(TypeError, alias, marker, x=marker)
    rejects(TypeError, alias, other=marker)
    rejects(TypeError, alias)
    rejects(TypeError, alias, marker, marker)
"#
                ),
                Some(&scope),
                None,
            )?;
        }
        let close = shared.get_item("client")?.unwrap().call_method0("aclose")?;
        event_loop.call_method1("run_until_complete", (close,))?;
        shared.get_item("sqlite")?.unwrap().call_method0("close")?;
        event_loop.call_method0("close")?;
        asyncio.call_method1("set_event_loop", (py.None(),))?;
        Ok(())
    })
}
