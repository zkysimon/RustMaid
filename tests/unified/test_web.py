"""Exercise both releases' HTTP operations on one running, offline plugin dispatcher."""

import asyncio
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
API = "/pagermaid/api"
DENIED = {"detail": "登录验证失败或已失效，请重新登录"}

# Modify's 24 operations. Pyro added one HTML page and three passkey API operations.
LEGACY_GET = {
    "get_local_plugins",
    "get_remote_plugins",
    "status",
    "log",
    "run_eval",
    "run_sh",
    "command_alias",
    "test_command_alias",
    "get_ignore_group_list",
    "web_login",
}
LEGACY_POST = {
    "set_local_plugin_status",
    "remove_local_plugin",
    "set_remote_plugin_status",
    "bot_update",
    "bot_restart",
    "login",
    "command_alias",
    "set_ignore_group_status",
    "clear_ignore_group",
    "web_login",
}


class UnifiedWebTests(unittest.TestCase):
    def test_mixed_account_console(self):
        with patch.object(sys, "path", [str(ROOT / "tests/compat"), *sys.path]):
            from compare import child_environment

        with tempfile.TemporaryDirectory(prefix="pagermaid-web-") as name:
            directory = Path(name).resolve()
            (directory / "data").mkdir()
            shutil.copyfile(ROOT / "config.gen.yml", directory / "data/config.yml")
            shutil.copytree(
                ROOT / "languages/built-in", directory / "languages/built-in"
            )
            plugins = directory / "plugins"
            plugins.mkdir()
            for name in ("recall.py", "remember.py"):
                shutil.copyfile(HERE / "fixtures" / name, plugins / name)
            result = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    "-X",
                    "utf8",
                    str(Path(__file__).resolve()),
                    "--instance",
                ],
                cwd=directory,
                env=child_environment(directory),
                capture_output=True,
                check=False,
                encoding="utf-8",
                errors="replace",
                timeout=180,
            )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    async def instance(self):
        sys.path.insert(0, str(HERE))
        from offline import product

        async with product(ROOT) as (stream, view, services):
            import httpx2

            from pagermaid.config import Config
            from pagermaid.web import web

            for host, key in (
                ("0.0.0.0", ""),
                ("::", "secret_key"),
                ("public.invalid", "RANDOM_STRING_HERE"),
            ):
                with patch.multiple(
                    Config, WEB_ENABLE=True, WEB_HOST=host, WEB_SECRET_KEY=key
                ):
                    with self.assertRaisesRegex(ValueError, "WEB_SECRET_KEY"):
                        web.init_web()
                    with self.assertRaisesRegex(ValueError, "WEB_SECRET_KEY"):
                        await web.start()
                    self.assertIsNone(web.web_server)
            with patch.object(Config, "WEB_HOST", "0.0.0.0"):
                web.init_web()
            async with httpx2.AsyncClient(
                transport=httpx2.ASGITransport(app=web.app),
                base_url="http://127.0.0.1",
                trust_env=False,
            ) as self.http:
                # A configuration reload cannot turn a public app into a keyless one.
                with patch.multiple(
                    Config, WEB_HOST="127.0.0.1", WEB_SECRET_KEY="random_string_here"
                ):
                    self.assertEqual(
                        (await self.http.get(API + "/status")).status_code, 503
                    )
                    self.assertEqual(
                        (await self.http.post(API + "/login", json={})).status_code, 503
                    )
                await self.check_contract(web, Config)
                await self.check_account_login(stream.primary)
                await self.check_commands(stream, services)
                await self.check_catalogs(services)
                self.assertEqual((await view.get_me()).id, services.bot.me.id)
                await self.check_maintenance(web, services.bot.me.id)

    async def ok(self, method, endpoint, **kwargs):
        response = await self.http.request(method, API + "/" + endpoint, **kwargs)
        self.assertEqual(response.status_code, 200, endpoint)
        body = response.json()
        self.assertEqual(body["status"], 0, body)
        return body.get("data")

    async def check_contract(self, web, config):
        from pagermaid.version import pgm_version, pgm_version_code

        get = LEGACY_GET | {"help", "health", "web_login_passkey"}
        post = LEGACY_POST | {"web_login_passkey", "web_login_passkey_2fa"}
        html = {"/", "/admin", "/login", "/web_login", "/web_login_passkey"}
        expected = (
            {(p, "get") for p in html}
            | {(API + "/" + p, "get") for p in get}
            | {(API + "/" + p, "post") for p in post}
        )
        schema = web.app.openapi()
        self.assertEqual(
            {(path, method) for path, ops in schema["paths"].items() for method in ops},
            expected,
        )
        for path, method in sorted(expected):
            if path not in {"/", "/admin", "/login", API + "/login"}:
                denied = await self.http.request(method, path)
                self.assertEqual(
                    (denied.status_code, denied.json()), (400, DENIED), (method, path)
                )
        redirect = await self.http.get("/", follow_redirects=False)
        self.assertEqual(
            (redirect.status_code, redirect.headers["location"]), (307, "/admin")
        )
        failed = await self.http.post(API + "/login", json={"password": "wrong"})
        self.assertEqual(failed.json()["status"], -100)
        self.assertNotIn("set-cookie", failed.headers)
        login = await self.ok("POST", "login", json={"password": config.WEB_SECRET_KEY})
        self.assertEqual(login["version"], pgm_version_code)
        self.assertEqual(login["token"], self.http.cookies.get("token_ck"))
        self.assertEqual(
            (await self.http.get(API + "/status")).json()["version"], pgm_version
        )
        health = await self.http.get(API + "/health")
        self.assertEqual(health.status_code, 200)
        diagnostics = health.json()
        self.assertTrue(diagnostics["authorized"])
        self.assertGreaterEqual(diagnostics["workers_alive"], 1)
        self.assertIn("quarantined", diagnostics["plugins"])
        self.assertIn("quarantined", diagnostics["watchdog"])
        self.assertNotIn(config.WEB_SECRET_KEY, health.text)
        denied = await self.http.get(API + "/status", headers={"token": "invalid"})
        self.assertEqual((denied.status_code, denied.json()), (400, DENIED))
        self.http.cookies.clear()
        for credential in (login["token"], config.WEB_SECRET_KEY):
            data = await self.http.get(API + "/status", headers={"token": credential})
            self.assertEqual(data.json()["version"], pgm_version)
        await self.ok("POST", "login", json={"password": config.WEB_SECRET_KEY})

        for path in html - {"/"}:
            page = await self.http.get(path)
            self.assertEqual(page.status_code, 200)
            self.assertIn("text/html", page.headers["content-type"])
            self.assertIn("PagerMaid", page.text)
            self.assertNotIn("PagerMaid-Pyro", page.text)
            self.assertNotIn("PagerMaid-Modify", page.text)
        admin = (await self.http.get("/admin")).text
        for link in (
            "/web_login",
            "/web_login_passkey",
            API + "/help",
            "post:" + API + "/bot_update",
            "post:" + API + "/bot_restart",
        ):
            self.assertIn(link, admin)

    async def check_account_login(self, bot):
        from pagermaid.web import _client
        from pagermaid.web.api import web_login as qr
        from pagermaid.web.api import web_login_passkey as passkey
        from pyromod.methods.sign_in_passkey import (
            CredentialModel,
            PasskeyLoginOptionsModel,
        )

        for path in ("web_login", "web_login_passkey"):
            self.assertEqual(
                (await self.http.get(API + "/" + path)).json(),
                {"status": 0, "msg": "已登录"},
            )
        owner = bot.me
        options = PasskeyLoginOptionsModel(
            challenge="test",
            rpId="example.invalid",
            timeout=1000,
            userVerification="required",
        )
        assertion = {
            "id": "test",
            "rawId": "test",
            "type": "public-key",
            "response": dict.fromkeys(
                ("authenticatorData", "clientDataJSON", "signature", "userHandle"),
                "test",
            ),
        }
        with (
            patch.object(bot, "me", None),
            patch.object(
                qr,
                "authorize_by_qrcode_web",
                AsyncMock(side_effect=qr.QRCodeWebCodeError("qr")),
            ) as scan,
            patch.object(
                passkey, "get_passkey_options", AsyncMock(return_value=options)
            ) as parameters,
            patch.object(
                passkey,
                "authorize_by_passkey_web",
                AsyncMock(side_effect=[qr.QRCodeWebNeedPWDError("hint"), None]),
            ) as verify,
            patch.object(
                _client, "fetch_user", AsyncMock(return_value=owner)
            ) as fetch_user,
            patch.object(_client, "initialize", AsyncMock()) as initialize,
            patch.object(qr, "load_all", AsyncMock()) as load,
        ):
            self.assertEqual(
                (await self.http.get(API + "/web_login")).json(),
                {"status": 1, "msg": "未扫码", "content": "qr"},
            )
            scan.assert_awaited_once_with(bot)
            qr_url = API + "/web_login"
            reply = await self.http.post(qr_url, json={"password": "unused"})
            self.assertEqual(reply.json(), {"status": 0, "msg": "无需密码"})
            scan.side_effect = qr.QRCodeWebNeedPWDError("hint")
            self.assertEqual((await self.http.get(qr_url)).json()["status"], 2)
            reply = await self.http.post(qr_url, json={"password": "wrong"})
            self.assertEqual(
                reply.json(), {"status": 2, "msg": "密码错误", "content": "hint"}
            )
            scan.assert_awaited_with(bot, "wrong")
            scan.side_effect = qr.AuthTokenExpired()
            reply = await self.http.post(qr_url, json={"password": "expired"})
            self.assertEqual(
                reply.json(), {"status": 3, "msg": "登录状态过期，请重新扫码登录"}
            )
            self.assertEqual(
                (await self.http.get(API + "/web_login_passkey")).json(),
                {"status": 1, "msg": "Success", "content": options.model_dump()},
            )
            parameters.assert_awaited_once_with(bot)
            endpoint = API + "/web_login_passkey"
            self.assertEqual((await self.http.post(endpoint, json={})).status_code, 422)
            self.assertEqual(
                (await self.http.post(endpoint, json=assertion)).json(),
                {"status": 2, "msg": "需要密码", "content": "hint"},
            )
            client, credential = verify.await_args.args
            self.assertIs(client, bot)
            self.assertIsInstance(credential, CredentialModel)
            await self.ok("POST", "web_login_passkey_2fa", json={"password": "test"})
            verify.assert_awaited_with(bot, None, "test")
            self.assertEqual(
                (await self.http.get(API + "/web_login")).json()["msg"], "已登录"
            )
            await qr.web_login.init()
            initialize.assert_awaited_once_with(bot)
            fetch_user.assert_awaited_once_with(bot)
            load.assert_awaited_once()

    async def check_commands(self, stream, services):
        from offline import GROUP
        from pyrogram.enums import ChatType
        from pyrogram.types import Chat
        from pyrogram.utils import get_channel_id

        from pagermaid.common.alias import AliasManager
        from pagermaid.common.ignore import ignore_groups_manager

        async def help_rows():
            return {
                row["command"]: row for row in (await self.ok("GET", "help"))["rows"]
            }

        commands = await help_rows()
        self.assertIn("Remember a word", commands["remember"]["use"])
        self.assertIn("Recall a word", commands["recall"]["use"])
        aliases = [{"command": "remember", "alias": "memo"}]
        await self.ok("POST", "command_alias", json={"items": aliases})
        self.assertEqual(
            (await self.ok("GET", "command_alias"))["items"],
            AliasManager().get_all_alias_dict(),
        )
        self.assertEqual(
            (
                await self.ok(
                    "GET", "test_command_alias", params={"message": "remember blue"}
                )
            )["new_msg"],
            "memo blue",
        )
        self.assertIn("memo", await help_rows())
        self.assertEqual(
            [q.message for q in await stream.send(",memo blue")], ["Remembered blue"]
        )
        self.assertEqual(
            [q.message for q in await stream.send("-recall test")], ["Recall test blue"]
        )

        group = Chat(
            client=services.bot, id=-GROUP, type=ChatType.GROUP, title="Web test"
        )
        # A previously stored Modify web setting takes effect before the dashboard is opened.
        services.sqlite["ignore_groups.sub"] = [str(GROUP)]
        self.assertTrue(ignore_groups_manager.check_id(-GROUP))
        with patch.object(
            services.bot,
            "get_dialogs_list",
            AsyncMock(return_value=[SimpleNamespace(chat=group)]),
        ):
            await self.ok(
                "POST", "set_ignore_group_status", json={"id": -GROUP, "status": 0}
            )
            self.assertFalse(ignore_groups_manager.check_id(-GROUP))
            await self.ok(
                "POST", "set_ignore_group_status", json={"id": GROUP, "status": 1}
            )
            self.assertEqual(ignore_groups_manager.get_subs(), [-GROUP])
            (record,) = (await self.ok("GET", "get_ignore_group_list"))["groups"]
            self.assertEqual(
                (record["id"], record["title"], record["status"]),
                (-GROUP, group.title, True),
            )
        for text in (",memo ignored", "-recall ignored"):
            self.assertEqual(await stream.send(text, chat=-GROUP), [])
        await self.ok("POST", "clear_ignore_group")
        self.assertFalse(ignore_groups_manager.check_id(-GROUP))

        channel_id = get_channel_id(GROUP)
        channel = Chat(
            client=services.bot,
            id=channel_id,
            type=ChatType.SUPERGROUP,
            title="Second group",
        )
        dialogs = [SimpleNamespace(chat=item) for item in (group, channel)]
        with patch.object(
            services.bot, "get_dialogs_list", AsyncMock(return_value=dialogs)
        ):
            ambiguous = await self.http.post(
                API + "/set_ignore_group_status", json={"id": GROUP, "status": 1}
            )
            self.assertNotEqual(ambiguous.json()["status"], 0)
            self.assertFalse(ignore_groups_manager.get_subs())
            services.sqlite["ignore_groups.sub"] = [GROUP]
            await self.ok(
                "POST", "set_ignore_group_status", json={"id": -GROUP, "status": 0}
            )
            self.assertEqual(ignore_groups_manager.get_subs(), [channel_id])
        await self.ok("POST", "clear_ignore_group")

        local = await self.ok("GET", "get_local_plugins")
        self.assertEqual([row["name"] for row in local["rows"]], ["recall", "remember"])
        await self.ok(
            "POST", "set_local_plugin_status", json={"plugin": "recall", "status": 0}
        )
        self.assertTrue(Path("plugins/recall.py.disabled").is_file())
        self.assertNotIn("recall", await help_rows())
        await self.ok(
            "POST", "set_local_plugin_status", json={"plugin": "recall", "status": 1}
        )
        self.assertIn("recall", await help_rows())

    async def check_catalogs(self, services):
        import httpx2

        from pagermaid.common.plugin import plugin_manager

        row = {
            "name": "sample",
            "section": "test",
            "maintainer": "test",
            "size": "1",
            "supported": True,
            "version": 1.0,
        }
        with (
            patch.object(
                plugin_manager, "fetch_remote_url", AsyncMock(return_value=[row])
            ),
            patch.object(
                services.client,
                "get",
                AsyncMock(return_value=httpx2.Response(200, text="# fixture")),
            ) as download,
        ):
            remote = await self.ok("GET", "get_remote_plugins")
            self.assertEqual(
                [item["name"] for item in remote["rows"]],
                ["modify:sample", "pyro:sample"],
            )
            wanted = remote["rows"][0]
            await self.ok(
                "POST",
                "set_remote_plugin_status",
                json={"plugin": wanted["name"], "status": 1},
            )
            download.assert_awaited_once_with(
                wanted["remote_source"] + "sample/main.py"
            )
            installed = (await self.ok("GET", "get_remote_plugins"))["rows"]
            self.assertEqual([item["status"] for item in installed], [True, False])
            self.assertEqual(plugin_manager.installed_dialect("sample"), "modify")
            await self.ok(
                "POST",
                "set_remote_plugin_status",
                json={"plugin": "pyro:sample", "status": 0},
            )
            self.assertTrue(Path("plugins/sample.py").is_file())
            await self.ok(
                "POST",
                "set_remote_plugin_status",
                json={"plugin": wanted["name"], "status": 0},
            )
            self.assertFalse(Path("plugins/sample.py").exists())
            download.return_value = httpx2.Response(503)
            failed = await self.http.post(
                API + "/set_remote_plugin_status",
                json={"plugin": wanted["name"], "status": 1},
            )
            self.assertNotEqual(failed.json()["status"], 0)
            self.assertIsNone(plugin_manager.get_local_plugin("sample"))
        await self.ok("POST", "remove_local_plugin", json={"plugin": "recall"})
        self.assertIsNone(plugin_manager.get_local_plugin("recall"))

    async def check_maintenance(self, web, account_id):
        from pagermaid.web.api import bot_info, status

        with Path("data/pagermaid.log.txt").open("a", encoding="utf-8") as log:  # noqa: ASYNC230 - local fixture
            print("web-log-test", file=log)
        self.assertEqual(
            (await self.http.get(API + "/log", params={"num": 1})).text.strip(),
            "web-log-test",
        )
        with patch.object(
            status, "execute", AsyncMock(return_value="fixture")
        ) as execute:
            response = await self.http.get(API + "/run_sh", params={"cmd": "fixture"})
            self.assertEqual(response.text.strip(), "fixture")
            execute.assert_awaited_once_with("fixture")
        response = await self.http.get(
            API + "/run_eval",
            params={
                "cmd": "print(client.me.id, e is msg is message is context is reply is chat is None)"
            },
        )
        self.assertEqual(response.text.strip(), f"{account_id} True")
        with patch.object(bot_info, "update", AsyncMock()) as update:
            await self.ok("POST", "bot_update")
            update.assert_awaited_once_with()
        self.assertEqual((await self.http.post(API + "/bot_restart")).json(), {})
        self.assertTrue(web.shutdown_event.is_set())


if __name__ == "__main__":
    if sys.argv[1:] == ["--instance"]:
        asyncio.run(UnifiedWebTests().instance())
    else:
        unittest.main()
