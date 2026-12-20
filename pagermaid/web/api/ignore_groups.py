from fastapi import APIRouter
from starlette.responses import JSONResponse

from pagermaid.common.ignore import get_group_list, ignore_groups_manager
from pagermaid.web.api.utils import authentication

route = APIRouter(default_response_class=JSONResponse, dependencies=[authentication()])


@route.get("/get_ignore_group_list")
async def get_ignore_group_list():
    try:
        groups = [
            {**row, "status": ignore_groups_manager.check_id(row["id"])}
            for row in await get_group_list()
        ]
        return {"status": 0, "msg": "ok", "data": {"groups": groups}}
    except Exception:
        return {"status": -100, "msg": "获取群组列表失败"}


@route.post("/set_ignore_group_status")
async def set_ignore_group_status(data: dict):
    cid = data.get("id")
    status = data.get("status")
    try:
        if type(cid) not in (str, int):
            raise ValueError
        cid = int(cid)
    except ValueError:
        return {"status": -100, "msg": "无效的群组 ID"}
    try:
        await ignore_groups_manager.set_status(cid, status)
    except ValueError as error:
        return {"status": -100, "msg": str(error)}
    return {"status": 0, "msg": f"成功{'忽略' if status else '取消忽略'} {cid}"}


@route.post("/clear_ignore_group")
async def clear_ignore_group():
    ignore_groups_manager.clear_subs()
    return {"status": 0, "msg": "成功清空忽略列表"}
