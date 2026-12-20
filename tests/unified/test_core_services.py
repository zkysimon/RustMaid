"""Configuration, permission policy and plugin helpers of the installed application."""

import importlib
import json
import os
import sys
import unittest
from contextlib import redirect_stdout
from datetime import timedelta
from io import StringIO
from pathlib import Path
from types import ModuleType
from unittest.mock import AsyncMock, call, patch

from .service_fixtures import service_instance


class ConfigurationTests(unittest.IsolatedAsyncioTestCase):
    def test_first_start_generates_exact_template_then_reads_it(self):
        with service_instance(first_run=True):
            with self.assertRaises(SystemExit) as stop, redirect_stdout(StringIO()):
                importlib.import_module("pagermaid.config")
            self.assertEqual(stop.exception.code, 1)
            self.assertEqual(
                Path("data/config.yml").read_bytes(),
                Path("config.gen.yml").read_bytes(),
            )
            settings = importlib.import_module("pagermaid.config").Config
            self.assertEqual(settings.WEB_PORT, 3333)
            self.assertFalse(settings.WEB_ENABLE)
            self.assertIsNone(settings.PROXY)

    def test_environment_overrides_and_existing_plugin_references_survive_reload(self):
        with service_instance():
            from pagermaid import config
            from pagermaid.utils._config_utils import alias_command, lang

            original = config.Config
            catalogs = Path("languages/built-in")
            (catalogs / "en.yml").write_text(
                "hello: Hello\nfallback: English\n", encoding="utf-8"
            )
            (catalogs / "custom.yml").write_text("hello: Bonjour\n", encoding="utf-8")
            aliases = Path("data/alias.json")
            aliases.write_text("incomplete JSON", encoding="utf-8")
            with (
                patch.dict(
                    os.environ,
                    {
                        "API_ID": "6789",
                        "PGM_PGM_SILENT": "off",
                        "WEB_PORT": "4321",
                        "PGM_PROXY_ADDRESS": "localhost",
                        "PGM_PROXY_PORT": "8081",
                        "PGM_LANGUAGE": "missing",
                    },
                ),
                redirect_stdout(StringIO()),
            ):
                importlib.reload(config)
                self.assertIs(original, config.Config)
                self.assertEqual(
                    (original.API_ID, original.SILENT, original.WEB_PORT),
                    (6789, 0, 4321),
                )
                self.assertEqual(
                    original.PROXY,
                    {"scheme": "socks5", "hostname": "localhost", "port": 8081},
                )
                self.assertEqual(original.alias_dict, {})
                self.assertEqual(lang("hello"), "Hello")
                os.environ["PGM_LANGUAGE"] = "custom"
                aliases.write_text('{"ping":"p"}', encoding="utf-8")
                importlib.reload(config)
            self.assertEqual(
                [lang(name) for name in ("hello", "fallback", "unknown")],
                ["Bonjour", "English", "unknown"],
            )
            self.assertEqual(
                (alias_command("ping"), alias_command("ping", True)), ("p", "ping")
            )

    async def test_alias_validation_and_failed_publication_preserve_previous_mapping(
        self,
    ):
        with service_instance():
            # Reloading after a successful save would otherwise start every plugin.
            reload_module = ModuleType("pagermaid.common.reload")
            reload_module.reload_all = AsyncMock()
            sys.modules[reload_module.__name__] = reload_module
            from pagermaid.common.alias import AliasManager
            from pagermaid.config import Config

            current = Config.alias_dict
            path = Path("data/alias.json")
            AliasManager.add_alias("one", "1")
            before = path.read_bytes()
            files = set(path.parent.iterdir())
            self.assertEqual(
                AliasManager().test_alias("one  some text "), "1  some text "
            )
            with self.assertRaises(ValueError):
                await AliasManager.save_from_web(
                    [{"command": "two", "alias": "2"}, {"command": "bad"}]
                )
            with (
                patch.object(Path, "replace", side_effect=OSError("write failure")),
                self.assertRaises(OSError),
            ):
                AliasManager.delete_alias("one")
            reload_module.reload_all.assert_not_awaited()
            self.assertEqual((path.read_bytes(), current), (before, {"one": "1"}))
            self.assertEqual(set(path.parent.iterdir()), files)
            await AliasManager.save_from_web([{"command": "ping", "alias": "p"}])
            self.assertIs(Config.alias_dict, current)
            self.assertEqual(json.loads(path.read_bytes()), {"ping": "p"})
            self.assertEqual(current, {"ping": "p"})
            reload_module.reload_all.assert_awaited_once_with()


class PermissionTests(unittest.TestCase):
    def test_group_grant_with_individual_exclusion_persists(self):
        with service_instance():
            from pagermaid import group_manager as roles

            roles.add_user_to_group("42", "admin")
            self.assertTrue(roles.enforce_permission(42, "modules.ping"))
            self.assertFalse(roles.enforce_permission(42, "system.sh"))
            exclusion = roles.Permission("-modules.ping")
            roles.add_permission_for_user("42", exclusion)
            roles.permissions.load_policy()
            self.assertFalse(roles.enforce_permission(42, "modules.ping"))
            self.assertTrue(roles.enforce_permission(42, "modules.time"))
            roles.remove_permission_for_user("42", exclusion)
            self.assertTrue(roles.enforce_permission(42, "modules.ping"))
            roles.remove_user_from_group("42", "admin")
            roles.permissions.load_policy()
            self.assertFalse(roles.enforce_permission(42, "modules.ping"))

    def test_wildcard_grants_and_group_rename_preserve_membership(self):
        with service_instance():
            from pagermaid import group_manager as roles

            names = [
                "plugins.clock",
                "plugins.clockset",
                "plugins.other",
                "modules.clock",
            ]
            roles.all_permissions.extend(map(roles.Permission, names))
            wildcard = roles.Permission("plugins.clock*")
            self.assertEqual(
                [item.name for item in roles.parse_pen(wildcard)], names[:2]
            )
            roles.add_permission_for_group("editors", wildcard)
            roles.add_user_to_group("7", "editors")
            roles.rename_group("editors", "staff")
            roles.rename_group("staff", "staff")
            roles.permissions.load_policy()
            self.assertEqual(roles.permissions.get_roles_for_user("7"), ["staff"])
            self.assertTrue(roles.enforce_permission(7, "plugins.clockset"))
            self.assertFalse(roles.enforce_permission(7, "modules.clock"))
            self.assertFalse(roles.enforce_permission(7, "plugins.other"))
            roles.remove_permission_for_group("staff", wildcard)
            self.assertFalse(roles.enforce_permission(7, "plugins.clock"))
            with self.assertRaises(ValueError):
                roles.parse_pen(roles.Permission("unknown.*"))
            with self.assertRaises(ValueError):
                roles.enforce_permission(7, "plugins")


class PluginHelperTests(unittest.IsolatedAsyncioTestCase):
    def test_distribution_is_checked_by_import_name_after_install(self):
        with service_instance():
            from pagermaid.utils import _eval

            with (
                patch.object(
                    _eval,
                    "find_spec",
                    side_effect=[ModuleNotFoundError(), object(), object()],
                ) as lookup,
                patch.object(_eval, "install_package", return_value=0) as install,
            ):
                self.assertTrue(_eval.pip_install("sample-dist", ">=1", "sample.api"))
                self.assertTrue(_eval.pip_install("sample-dist", ">=1", "sample.api"))
            self.assertEqual(lookup.call_args_list, [call("sample.api")] * 3)
            install.assert_called_once_with(["sample-dist>=1"], sys.executable)

    async def test_cache_binds_defaults_and_keeps_argument_boundaries(self):
        with service_instance():
            from pagermaid.common.cache import cache

            calls = []

            @cache()
            async def collect(a, b="default"):
                calls.append((a, b))
                return len(calls)

            self.assertEqual(
                await collect([1, 2]), await collect(a=[1, 2], b="default")
            )
            self.assertNotEqual(
                await collect("x|b_y", "z"), await collect("x", "y|b_z")
            )
            self.assertEqual(len(calls), 3)

    async def test_cache_retries_exceptions_and_expires_results(self):
        with service_instance():
            from pagermaid.common.cache import cache

            operation = AsyncMock(side_effect=[LookupError(), 2])

            @cache()
            async def fetch():
                return await operation()

            with self.assertRaises(LookupError):
                await fetch()
            self.assertEqual(await fetch(), 2)
            self.assertEqual(await fetch(), 2)
            self.assertEqual(operation.await_count, 2)

            values = iter(("first", "second"))

            @cache(ttl=timedelta(seconds=-1))
            async def expired():
                return next(values)

            self.assertEqual((await expired(), await expired()), ("first", "second"))
