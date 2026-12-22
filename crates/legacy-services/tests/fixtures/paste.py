"""Check the explicit paste helper without contacting its HTTP service."""
from inspect import iscoroutinefunction, signature
from types import SimpleNamespace
from typing import Optional
from unittest import TestCase
from unittest.mock import AsyncMock, patch


async def check_paste(module):
    paste = module.paste_pb
    assert iscoroutinefunction(paste)
    sig = signature(paste)
    assert tuple(sig.parameters) == ("content", "private", "sunset")
    assert sig.parameters["content"].annotation is str
    assert sig.parameters["private"].default is True
    assert sig.parameters["sunset"].default == 3600
    assert sig.return_annotation == Optional[str]

    url = "https://fars.ee"
    payload = "test text\n第二行"
    location = "https://example.invalid/paste"
    reply = SimpleNamespace(is_error=False, headers={"location": location})
    first = SimpleNamespace(post=AsyncMock())
    client = SimpleNamespace(post=AsyncMock(return_value=reply))
    check = TestCase()
    with patch.object(module, "httpx_client", first):
        pending = paste(content=payload)
        with check.assertRaises(TypeError):
            paste(payload, content=payload)
        first.post.assert_not_called()
        with patch.object(module, "httpx_client", client):
            assert await pending == location
            first.post.assert_not_called()
            client.post.assert_awaited_once_with(url, data={"c": payload, "p": "1", "sunset": 3600})

            reply.headers.clear()
            assert await paste("", private=False, sunset=0) is None
            client.post.assert_awaited_with(url, data={"c": ""})

            reply.is_error = True
            reply.headers["location"] = location
            assert await paste(payload, True, 60) is None
            client.post.assert_awaited_with(url, data={"c": payload, "p": "1", "sunset": 60})

            failure = OSError("synthetic request failure")
            client.post.side_effect = failure
            with check.assertRaises(OSError) as error:
                await paste(payload)
            assert error.exception is failure
