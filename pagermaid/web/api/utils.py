import datetime
import jwt
from typing import Optional

from fastapi import Cookie, Depends, Header, HTTPException

from pagermaid.config import Config
from pagermaid.web._bind import request_key

ALGORITHM = "HS256"
TOKEN_EXPIRE_MINUTES = 30


def authentication():
    def inner(token: Optional[str] = Header(None), token_ck: str = Cookie(None)):
        secret = request_key(Config.WEB_SECRET_KEY)
        credential = token or token_ck
        if secret and credential != secret:
            try:
                jwt.decode(credential, secret, algorithms=[ALGORITHM])
            except (jwt.PyJWTError, AttributeError):
                raise HTTPException(
                    status_code=400, detail="登录验证失败或已失效，请重新登录"
                ) from None

    return Depends(inner)


def create_token():
    data = {
        "exp": datetime.datetime.now(datetime.timezone.utc)
        + datetime.timedelta(minutes=TOKEN_EXPIRE_MINUTES),
    }
    return jwt.encode(data, request_key(Config.WEB_SECRET_KEY), algorithm=ALGORITHM)
