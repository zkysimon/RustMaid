from fastapi import APIRouter
from fastapi.responses import JSONResponse
from pyrogram.errors import BadRequest
from starlette.responses import HTMLResponse

from pagermaid.services import bot
from pagermaid.utils import logs
from pagermaid.web.api.utils import authentication
from pagermaid.web.api.web_login import UserModel, web_login
from pagermaid.web.html import get_web_login_passkey_html
from pyromod.methods.sign_in_passkey import (
    CredentialModel,
    authorize_by_passkey_web,
    get_passkey_options,
)
from pyromod.utils.errors import QRCodeWebNeedPWDError

route = APIRouter(dependencies=[authentication()], default_response_class=JSONResponse)
html_route = APIRouter(dependencies=[authentication()], default_response_class=HTMLResponse)
web_login_passkey_html = get_web_login_passkey_html()


@route.get("/web_login_passkey")
async def get_passkey_parameters():
    """Get passkey parameters for login"""
    async with web_login._lock:
        if web_login.has_login():
            return {"status": 0, "msg": "已登录"}
        try:
            await web_login.connect()
            data = await get_passkey_options(bot)
            return {"status": 1, "msg": "Success", "content": data.model_dump()}
        except Exception as error:
            message = f"Failed to get passkey parameters: {error}"
            logs.error(message)
            return {"status": 3, "msg": message}


async def _verify(credential=None, password=None):
    retry = password is not None
    async with web_login._lock:
        if web_login.has_login():
            return {"status": 0, "msg": "已登录"}
        try:
            if retry:
                if not web_login.need_password:
                    return {"status": 0, "msg": "无需密码"}
                await authorize_by_passkey_web(bot, None, password)
            else:
                await web_login.connect()
                if not web_login.is_authorized:
                    await authorize_by_passkey_web(bot, credential)
            return await web_login._finish()
        except QRCodeWebNeedPWDError as error:
            return web_login._password_required(error, retry)
        except BadRequest as error:
            return {"status": 3, "msg": error.MESSAGE}
        except Exception as error:
            operation = "2fa" if retry else "Passkey"
            logs.error(f"{operation} verification failed: {error}")
            return {"status": 3, "msg": str(type(error))}


@route.post("/web_login_passkey")
async def verify_passkey(credential: CredentialModel):
    """Verify passkey credential"""
    return await _verify(credential=credential)


@route.post("/web_login_passkey_2fa")
async def verify_2fa(user: UserModel):
    """Verify 2FA password"""
    return await _verify(password=user.password)


@html_route.get("/web_login_passkey")
async def get_web_login_passkey():
    return web_login_passkey_html
