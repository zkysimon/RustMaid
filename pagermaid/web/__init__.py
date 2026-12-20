import asyncio
import errno

from fastapi import FastAPI
from fastapi.responses import HTMLResponse
from starlette.middleware.cors import CORSMiddleware
from starlette.responses import RedirectResponse

from pagermaid.config import Config
from pagermaid.utils import logs
from pagermaid.web._bind import (
    PRIVATE_KEY_REQUIRED,
    PrivateKeyMiddleware,
    has_private_key,
    is_loopback,
)
from pagermaid.web.api import base_api_router, base_html_router
from pagermaid.web.html import PRODUCT_NAME
from pagermaid.web.pages import admin_app, login_page

requestAdaptor = """
requestAdaptor(api) {
    api.headers["token"] = localStorage.getItem("token");
    return api;
},
"""
responseAdaptor = """
responseAdaptor(api, payload, query, request, response) {
    if (response.data.detail == '登录验证失败或已失效，请重新登录') {
        window.location.href = '/login'
        window.localStorage.clear()
        window.sessionStorage.clear()
        window.alert('登录验证失败或已失效，请重新登录')
    }
    return payload
},
"""
icon_path = "https://xtaolabs.com/pagermaid-logo.png"


class Web:
    def __init__(self):
        self.app: FastAPI = FastAPI(title=PRODUCT_NAME)
        self.web_server = None
        self.web_server_task = None
        self.shutdown_event: asyncio.Event = asyncio.Event()
        self._configured = False
        self._start_lock = asyncio.Lock()

    def _guard_bind(self, host):
        # Pin this listener's policy even if the configuration is reloaded.
        public = not is_loopback(host)
        self.app.state.requires_private_web_key = public
        if public and not has_private_key(Config.WEB_SECRET_KEY):
            raise ValueError(PRIVATE_KEY_REQUIRED)

    def init_web(self):
        host = Config.WEB_HOST
        if not self._configured or not is_loopback(host):
            self._guard_bind(host)
        if self._configured:
            return
        self.app.add_middleware(
            CORSMiddleware,
            allow_origins=Config.WEB_ORIGINS,
            allow_credentials=True,
            allow_methods=["*"],
            allow_headers=["*"],
        )
        self.app.add_middleware(PrivateKeyMiddleware)
        self.app.include_router(base_api_router)
        self.app.include_router(base_html_router)

        @self.app.get("/", response_class=RedirectResponse)
        async def index():
            return "/admin"

        @self.app.get("/admin", response_class=HTMLResponse)
        async def admin():
            return admin_app.render(
                site_title=f"{PRODUCT_NAME} 后台管理",
                site_icon=icon_path,
                requestAdaptor=requestAdaptor,
                responseAdaptor=responseAdaptor,
            )

        @self.app.get("/login", response_class=HTMLResponse)
        async def login():
            return login_page.render(
                site_title=f"登录 | {PRODUCT_NAME} 后台管理",
                site_icon=icon_path,
            )

        self._configured = True

    async def _run(self, server):
        try:
            await server.main_loop()
        finally:
            self.shutdown_event.set()
            await server.shutdown()

    async def start(self):
        if not Config.WEB_ENABLE:
            return

        from uvicorn import Config as ServerConfig

        from pagermaid.web._server import EmbeddedServer

        was_stopped = self.shutdown_event.is_set()
        async with self._start_lock:
            # A stop while another start held the lock applies to both callers.
            if not was_stopped and self.shutdown_event.is_set():
                return
            if self.web_server is not None:
                task = self.web_server_task
                if not task.done() and not self.web_server.should_exit:
                    return
                await self.web_server.shutdown()
                await asyncio.gather(task, return_exceptions=True)
                self.web_server = self.web_server_task = None

            host = Config.WEB_HOST
            self.init_web()
            self._guard_bind(host)
            self.shutdown_event.clear()
            if not Config.WEB_SECRET_KEY:
                logs.warning("未设置 WEB_SECRET_KEY ，请勿将 %s 暴露在公网", PRODUCT_NAME)

            config = ServerConfig(
                self.app, host=host, port=Config.WEB_PORT, log_config=None
            )
            config.load()
            server = EmbeddedServer(config)
            server.lifespan = config.lifespan_class(config)
            try:
                await server.startup()
                if server.should_exit:
                    raise SystemExit
            except OSError as error:
                await server.shutdown()
                if error.errno in (errno.EADDRINUSE, 10048):
                    logs.error("Web Server 端口被占用：%s", error)
                logs.error("Web Server 启动失败，正在退出")
                raise SystemExit from None
            except SystemExit:
                # Uvicorn unwinds its lifespan itself on bind and startup failures.
                if server.started:
                    await server.shutdown()
                logs.error("Web Server 启动失败，正在退出")
                raise
            except (asyncio.CancelledError, Exception):
                await server.shutdown()
                raise

            if self.shutdown_event.is_set():
                await server.shutdown()
                return
            self.web_server = server
            self.web_server_task = asyncio.create_task(self._run(server))
            logs.info("Web Server 启动成功")

    def stop(self):
        from pagermaid_compat.health import runtime
        if runtime.shutdown_event is self.shutdown_event:
            runtime.begin_stopping()
        self.shutdown_event.set()
        if self.web_server is not None:
            self.web_server.should_exit = True


web = Web()
