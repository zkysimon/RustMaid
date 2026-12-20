from fastapi import APIRouter
from fastapi.responses import JSONResponse

from pagermaid.common.plugin import plugin_manager
from pagermaid.common.reload import reload_all
from pagermaid.web.api.utils import authentication

route = APIRouter(default_response_class=JSONResponse, dependencies=[authentication()])


def _plugin_rows(plugins):
    rows = sorted((p.model_dump() for p in plugins), key=lambda row: row["name"])
    return {"status": 0, "msg": "ok", "data": {"rows": rows, "total": len(rows)}}


@route.get("/get_local_plugins")
async def get_local_plugins():
    return _plugin_rows(plugin_manager.plugins)


@route.post("/set_local_plugin_status")
async def set_local_plugin_status(data: dict):
    module_name: str = data.get("plugin")
    status: bool = data.get("status")
    if not (plugin := plugin_manager.get_local_plugin(module_name)):
        return {"status": -100, "msg": f"插件 {module_name} 不存在"}
    if plugin.status != bool(status):
        toggle = plugin_manager.enable_plugin if status else plugin_manager.disable_plugin
        if not toggle(module_name):
            return {"status": -100, "msg": f"无法更改插件 {module_name} 的状态"}
    await reload_all()
    return {"status": 0, "msg": f"成功{'开启' if status else '关闭'} {module_name}"}


@route.post("/remove_local_plugin")
async def remove_local_plugin(data: dict):
    module_name: str = data.get("plugin")
    if not plugin_manager.remove_plugin(module_name):
        return {"status": -100, "msg": f"插件 {module_name} 不存在"}
    await reload_all()
    return {"status": 0, "msg": f"成功卸载 {module_name}"}


@route.get("/get_remote_plugins")
async def get_remote_plugins():
    return _plugin_rows(await plugin_manager.load_remote_plugins())


@route.post("/set_remote_plugin_status")
async def set_remote_plugin_status(data: dict):
    module_name: str = data.get("plugin")
    status: bool = data.get("status")
    if not plugin_manager.remote_plugins:
        await plugin_manager.load_remote_plugins()
    if not plugin_manager.get_remote_plugin(module_name):
        return {"status": 1, "msg": f"插件 {module_name} 不存在"}
    if status:
        if not await plugin_manager.install_remote_plugin(module_name):
            return {"status": 1, "msg": f"安装插件 {module_name} 失败"}
    else:
        plugin_manager.remove_plugin(module_name)
    await reload_all()
    return {"status": 0, "msg": f"成功{'安装' if status else '卸载'} {module_name}"}
