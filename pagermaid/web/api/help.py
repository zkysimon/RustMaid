from fastapi import APIRouter
from fastapi.responses import JSONResponse

from pagermaid.static import help_messages
from pagermaid.web.api.utils import authentication

route = APIRouter()


@route.get("/help", response_class=JSONResponse, dependencies=[authentication()])
async def get_help():
    rows = [
        {**entry, "command": command}
        for command, entry in sorted(help_messages.items())
    ]
    return {"status": 0, "msg": "ok", "data": {"rows": rows, "total": len(rows)}}
