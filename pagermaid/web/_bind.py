from contextvars import ContextVar
from ipaddress import ip_address

from starlette.responses import JSONResponse

from pagermaid.config import Config

_request_key = ContextVar("pagermaid_web_request_key")
PRIVATE_KEY_REQUIRED = "监听非回环地址时，必须设置非默认的 WEB_SECRET_KEY"


def is_loopback(host):
    if not isinstance(host, str):
        return False
    if host.lower() in {"localhost", "localhost."}:
        return True
    try:
        address = ip_address(host)
    except ValueError:
        # Do not resolve arbitrary hostnames to decide whether authentication is required.
        return False
    mapped = getattr(address, "ipv4_mapped", None)
    return (mapped or address).is_loopback


def has_private_key(secret):
    return isinstance(secret, str) and secret.strip().casefold() not in {
        "", "secret_key", "random_string_here",
    }


def request_key(configured):
    return _request_key.get(configured)


class PrivateKeyMiddleware:
    """Keep each public request on one validated key across configuration reloads."""

    def __init__(self, app):
        self.app = app

    async def __call__(self, scope, receive, send):
        if scope["type"] not in {"http", "websocket"}:
            return await self.app(scope, receive, send)

        secret = Config.WEB_SECRET_KEY
        if getattr(scope["app"].state, "requires_private_web_key", False) and not has_private_key(secret):
            if scope["type"] == "websocket":
                await send({"type": "websocket.close", "code": 1008})
            else:
                response = JSONResponse({"detail": PRIVATE_KEY_REQUIRED}, status_code=503)
                await response(scope, receive, send)
            return

        token = _request_key.set(secret)
        try:
            await self.app(scope, receive, send)
        finally:
            _request_key.reset(token)
