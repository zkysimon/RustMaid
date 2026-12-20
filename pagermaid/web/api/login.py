from typing import Optional

from fastapi import APIRouter
from fastapi.responses import JSONResponse
from pydantic import BaseModel

from pagermaid.config import Config
from pagermaid.version import pgm_version_code
from pagermaid.web._bind import request_key
from pagermaid.web.api.utils import create_token


class UserModel(BaseModel):
    password: Optional[str] = None


route = APIRouter()


@route.post("/login", response_class=JSONResponse)
async def login(user: UserModel):
    secret = request_key(Config.WEB_SECRET_KEY)
    if not secret or user.password == secret:
        token = create_token()
        data = {
            "status": 0,
            "msg": "登录成功",
            "data": {"version": pgm_version_code, "token": token},
        }
        response = JSONResponse(content=data)
        response.set_cookie(key="token_ck", value=token, expires=1800)
        return response
    return {"status": -100, "msg": "登录失败，请重新输入密钥"}
