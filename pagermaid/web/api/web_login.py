import asyncio
import sys

from fastapi import APIRouter
from fastapi.responses import JSONResponse
from pydantic import BaseModel
from pyrogram.errors import AuthTokenExpired, BadRequest, Unauthorized
from starlette.responses import HTMLResponse

from pagermaid.common.reload import load_all
from pagermaid.services import bot
from pagermaid.utils import lang, logs
from pagermaid.web import _client
from pagermaid.web.api.utils import authentication
from pagermaid.web.html import get_web_login_html
from pyromod.methods.sign_in_qrcode import authorize_by_qrcode_web
from pyromod.utils.errors import QRCodeWebCodeError, QRCodeWebNeedPWDError

# Historical native SDK re-exports used by plugins.
GetState = _client.GetState
InitTakeoutSession = _client.InitTakeoutSession


class UserModel(BaseModel):
    password: str


class WebLogin:
    def __init__(self):
        self.is_authorized = False
        self.need_password = False
        self.password_hint = ""
        self._lock = asyncio.Lock()

    async def connect(self):
        self.is_authorized = await _client.connect(bot, self.is_authorized)

    @staticmethod
    async def initialize():
        await _client.initialize(bot)

    @staticmethod
    def has_login():
        return bot.me is not None

    @staticmethod
    async def init_bot():
        logs.info(f"{lang('save_id')} {bot.me.first_name}({bot.me.id})")
        await load_all()
        logs.info(lang("start"))

    async def _start_session(self):
        await self.connect()
        if not self.is_authorized:
            return
        try:
            bot.me = await _client.fetch_user(bot)
            if _client.is_bot(bot.me):
                sys.exit(0)
            await self.initialize()
            await self.init_bot()
        except BaseException as error:
            if isinstance(error, Unauthorized):
                self.is_authorized = False
            # A partial initialization must not make the next request report 已登录.
            bot.me = None
            raise

    async def init(self):
        async with self._lock:
            if self.has_login():
                return
            await self._start_session()

    async def _finish(self):
        self.is_authorized = True
        await self._start_session()
        if not self.has_login():
            raise RuntimeError("Telegram session is not authorized")
        self.need_password = False
        self.password_hint = ""
        return {"status": 0, "msg": "登录成功"}

    def _password_required(self, error, retry):
        self.need_password = True
        hint = error.hint or ""
        if not retry:
            self.password_hint = hint
        return {"status": 2, "msg": "密码错误" if retry else "需要密码", "content": hint}


route = APIRouter(dependencies=[authentication()], default_response_class=JSONResponse)
html_route = APIRouter(dependencies=[authentication()])
web_login = WebLogin()
web_login_html = get_web_login_html()


async def _qrcode(password=None):
    """QR polling and 2FA operate on the same Telegram session."""
    retry = password is not None
    async with web_login._lock:
        if web_login.has_login():
            return {"status": 0, "msg": "已登录"}
        try:
            if retry:
                if not web_login.need_password:
                    return {"status": 0, "msg": "无需密码"}
                await authorize_by_qrcode_web(bot, password)
            else:
                await web_login.connect()
                if not web_login.is_authorized:
                    await authorize_by_qrcode_web(bot)
            return await web_login._finish()
        except QRCodeWebCodeError as error:
            if not retry:
                web_login.need_password = False
            return {
                "status": 1,
                "msg": "需要重新扫码" if retry else "未扫码",
                "content": error.code,
            }
        except QRCodeWebNeedPWDError as error:
            return web_login._password_required(error, retry)
        except AuthTokenExpired:
            if retry:
                web_login.need_password = False
            return {"status": 3, "msg": "登录状态过期，请重新扫码登录"}
        except BadRequest as error:
            return {"status": 3, "msg": _client.error_message(error)}
        except Exception as error:
            return {"status": 3, "msg": str(type(error))}


@route.get("/web_login")
async def web_login_qrcode():
    return await _qrcode()


@route.post("/web_login")
async def web_login_password(user: UserModel):
    return await _qrcode(user.password)


@html_route.get("/web_login", response_class=HTMLResponse)
async def get_web_login():
    return web_login_html
