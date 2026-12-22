"""Offline fixture for the Rust profile/status helper bindings."""
import inspect
import os
import subprocess
import sys
from io import BytesIO
from types import ModuleType, SimpleNamespace
from unittest import TestCase
from unittest.mock import AsyncMock, patch

from telethon.tl import types
from telethon.tl.functions.channels import GetFullChannelRequest
from telethon.tl.functions.users import GetFullUserRequest

check = TestCase()


def check_wmic():
    def run(argv, *, stdin, stdout, timeout):
        assert os.fspath(argv[0]).endswith("WMIC.exe")
        assert argv[1:] == ["os", "get", "Caption"] and timeout == 5
        assert stdin == subprocess.DEVNULL
        stdout.write("Caption  \r\r\n  中文 OS\r\n".encode("gbk") + b"\xff")

    with patch("subprocess.run", side_effect=run):
        assert query_fixture() == ["Caption", "中文 OS"]
    with patch("subprocess.run", side_effect=subprocess.TimeoutExpired("wmic", 5)):
        assert query_fixture() == []
    with patch("subprocess.run", side_effect=FileNotFoundError):
        assert query_fixture() == (
            "WMIC.exe was not found... Make sure 'C:\\Windows\\System32\\wbem' is added to PATH."
        )
    with patch("subprocess.run", side_effect=PermissionError):
        with check.assertRaises(PermissionError):
            query_fixture()
    with patch("subprocess.run", side_effect=lambda argv, **kw: kw["stdout"].write(b"x" * 65537)):
        with check.assertRaisesRegex(ValueError, "64 KiB"):
            query_fixture()


def check_status(modules):
    status = modules["pagermaid.modules.status"]
    for name, params in (("wmic", ["command"]), ("partitions", []), ("neofetch_win", [])):
        fn = getattr(status, name)
        assert inspect.isfunction(fn) and not inspect.iscoroutinefunction(fn)
        assert list(inspect.signature(fn).parameters) == params
    assert inspect.signature(status.wmic).parameters["command"].annotation is str
    with patch("subprocess.run") as run:
        for command in ("cmd /c ver", "wmic os get Caption & whoami", "wmic os call reboot", "wmic /node:remote cpu get name", ""):
            with check.assertRaises(ValueError):
                status.wmic(command=command)
        run.assert_not_called()
        run.side_effect = FileNotFoundError
        missing = status.wmic(command="WMIC.EXE   cPu GET Name")
        assert missing.startswith("WMIC.exe was not found")

    psutil = ModuleType("psutil")
    psutil.disk_partitions = lambda: [SimpleNamespace(device=d) for d in ["C:/", "D:/"]]
    with patch.dict(sys.modules, psutil=psutil):
        with patch("shutil.disk_usage", side_effect=[PermissionError(), (4096, 1024, 3072)]) as usage:
            assert status.partitions() == ["      D: 1.0KiB / 4.0KiB (25.0%)"]
            assert [call.args for call in usage.call_args_list] == [("C:/",), ("D:/",)]
        for error, result in ((ZeroDivisionError, [(0, 0, 0)]), (FileNotFoundError, FileNotFoundError())):
            with patch("shutil.disk_usage", side_effect=result), check.assertRaises(error):
                status.partitions()

    info = {
        "wmic os get Caption": ["Caption", "Microsoft Windows Test"],
        "wmic baseboard get Manufacturer": missing,
        "wmic baseboard get product": [],
        "wmic cpu get name": ["Name", "other CPU", "cpu"],
        "wmic path win32_VideoController get name": ["Name", "gpu 1", "gpu 2"],
    }
    with patch.object(status, "wmic", side_effect=info.__getitem__), \
         patch.object(status, "partitions", return_value=["disk A", "disk B"]), \
         patch.object(status, "get_uptime", return_value="1 second"), \
         patch.object(status, "get_ram", return_value="sample"), \
         patch("getpass.getuser", return_value="tester"), patch("socket.gethostname", return_value="host"):
        assert status.neofetch_win() == (
            "<code>tester@host\n---------\nOS: Windows Test\nUptime: 1 second\n"
            "Motherboard: Unknown... (Unknown...)\nCPU: cpu\nGPU: gpu 1\nMemory: sample\n"
            "Disk:\ndisk A\ndisk B</code>"
        )


async def check_account():
    account = modify["pagermaid.modules.account"]
    names = ["download_profile_photo", "get_user_profile_caption", "get_channel_profile_caption"]
    for name in names:
        assert not hasattr(pyro["pagermaid.modules.account"], name)
        fn = getattr(account, name)
        assert inspect.iscoroutinefunction(fn)
        sig = inspect.signature(fn)
        assert list(sig.parameters) == ["context", "target_entity"]
        assert sig.parameters["context"].annotation == "Message"
        assert set(fn.__annotations__) == {"context", "target_entity", "return"}
    assert account.get_user_profile_caption.__annotations__["target_entity"] == "User"
    assert account.get_channel_profile_caption.__annotations__["return"] is str

    user = types.User(id=42, first_name="A\u2060B", bot=True, restricted=True)
    channel = types.Channel(88, "title", types.ChatPhotoEmpty(), None, username="room", megagroup=True, verified=True)
    client = AsyncMock()
    context = SimpleNamespace(client=client)
    with patch.object(account, "lang", side_effect=lambda key: key.removeprefix("profile_")):
        client.return_value = SimpleNamespace(users=[user], full_user=SimpleNamespace(about=None, common_chats_count=0))
        caption = await account.get_user_profile_caption(context=context, target_entity=user)
        request, = client.await_args.args
        assert isinstance(request, GetFullUserRequest) and request.id is user
        assert caption == (
            "**👤 name:**\n**username:** noset\n**ID:** `42`\n**fname:** [AB](tg://user?id=42)\n"
            "**lname:** noset\n**bio:** nobio\n**gic:** 0\n**verified:** no\n**restricted:** yes\n**type:** Bot\n"
        )
        client.return_value = SimpleNamespace(chats=[channel], full_chat=SimpleNamespace(about="about", participants_count=None))
        caption = await account.get_channel_profile_caption(context, channel)
        request, = client.await_args.args
        assert isinstance(request, GetFullChannelRequest) and request.channel is channel
        assert caption == (
            "**🏢 entity_info:**\n**username:** @room\n**ID:** `88`\n**title:** title\n**type:** group\n"
            "**bio:** about\n**members:** None\n**verified:** yes\n**restricted:** no"
        )
        client.return_value = SimpleNamespace(users=[], full_user=None)
        with check.assertRaises(IndexError):
            await account.get_user_profile_caption(context, user)

    get_photo = client.download_profile_photo
    for data in (None, b"", b"undecodable photo"):
        get_photo.return_value = data
        stream = await account.download_profile_photo(context, user)
        get_photo.assert_awaited_with(user, file=bytes, download_big=True)
        if data:
            assert isinstance(stream, BytesIO) and stream.name == "profile_photo.jpg"
            assert stream.tell() == 0 and stream.read() == data
        else:
            assert stream is None

    try:
        from PIL import Image
    except ModuleNotFoundError:
        Image = None
    if Image is not None:
        for width, height in [(300, 8), (600, 22), (601, 1)]:
            original = BytesIO()
            Image.new("RGBA", (width, height), "red").save(original, format="PNG")
            get_photo.return_value = original.getvalue()
            stream = await account.download_profile_photo(context, channel)
            assert stream.tell() == 0 and stream.name == "profile_photo.jpg"
            if width == 300:
                assert stream.read() == original.getvalue()
            else:
                with Image.open(stream) as result:
                    assert result.format == "JPEG" and result.mode == "RGB"
                    assert result.size == (300, max(1, height * 300 // width))
    with patch.dict(sys.modules, {"PIL": None}):
        sys.modules.pop("PIL.Image", None)
        get_photo.return_value = b"original bytes"
        stream = await account.download_profile_photo(context, user)
        assert stream.tell() == 0 and stream.read() == get_photo.return_value
    failed = RuntimeError("synthetic RPC failure")
    for name, sdk_method in ((names[0], get_photo), (names[1], client), (names[2], client)):
        sdk_method.side_effect = failed
        with check.assertRaises(RuntimeError) as caught:
            await getattr(account, name)(context, user)
        assert caught.exception is failed


check_wmic()
check_status(pyro)
check_status(modify)
loop.run_until_complete(check_account())
