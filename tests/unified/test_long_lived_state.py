"""Long-lived metadata and TTL caches remain bounded without discarding persistent state."""

import asyncio
import gc
import importlib.util
import tempfile
import unittest
import weakref
from datetime import timedelta
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from telethon import types
from telethon.sessions import MemorySession

from pagermaid_compat import attribution
from pagermaid_compat._peer_cache import initialize_caches
from pagermaid_compat.health_settings import DEFAULTS, parse_health


class CacheAndAttributionTests(unittest.IsolatedAsyncioTestCase):
    def test_metadata_is_bounded_and_names_do_not_accumulate(self):
        bound = 64
        host = SimpleNamespace(_entity_cache_limit=bound, session=MemorySession())
        initialize_caches(host)
        host._mb_entity_cache.set_self_user(1, False, 99)
        for i in range(2, 2050):
            peer = types.User(id=i, access_hash=i + 100, username=f"user{i}")
            host._mb_entity_cache.extend([peer], [])
            host.session.process_entities([peer])
        self.assertIsNotNone(host._mb_entity_cache.get(1))
        self.assertIsNone(host._mb_entity_cache.get(2))
        self.assertEqual(len(host._mb_entity_cache), bound)
        self.assertEqual(len(host.session._entities), bound)
        self.assertEqual(host.session.get_input_entity(2049).access_hash, 2149)
        for revision in range(250):
            host.session.process_entities(
                [types.User(id=2049, access_hash=2149, username=f"name{revision}")]
            )
        self.assertEqual(len(host.session._entities), bound)
        self.assertIsNone(host.session.get_entity_rows_by_username("name0"))
        self.assertEqual(
            host.session.get_entity_rows_by_username("name249"), (2049, 2149)
        )

    async def test_expired_unique_results_are_released(self):
        file = Path(__file__).resolve().parents[2] / "pagermaid/common/cache.py"
        spec = importlib.util.spec_from_file_location("cache_under_test", file)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)

        class Payload:
            pass

        @module.cache(timedelta(seconds=10))
        async def make(key):
            return Payload()

        now = [0.0]
        with patch.object(module, "monotonic", lambda: now[0]):
            refs = [weakref.ref(await make(i)) for i in range(5200)]
            self.assertLessEqual(sum(ref() is not None for ref in refs), 4096)
            now[0] += 11
            await make("new key")
            gc.collect()
            self.assertFalse(any(ref() is not None for ref in refs))

    async def test_plugin_label_only_during_synchronous_slices(self):
        markers, observations = [], []
        attribution.configure(markers.append)
        self.addCleanup(attribution.configure)
        enter, release = asyncio.Event(), asyncio.Event()

        async def handler():
            observations.append(markers[-1])
            enter.set()
            try:
                await release.wait()
            finally:
                observations.append(markers[-1])
            return 7

        task = asyncio.create_task(attribution.run_owned("demo", handler))
        await enter.wait()
        self.assertEqual(markers[-1], "")
        release.set()
        self.assertEqual(await task, 7)
        self.assertEqual(observations, ["demo", "demo"])
        self.assertEqual(markers[-1], "")

        enter.clear()
        release.clear()
        task = asyncio.create_task(attribution.run_owned("slow", handler))
        await enter.wait()
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertEqual(observations[-1], "slow")
        self.assertEqual(markers[-1], "")

    def test_old_configs_get_defaults_and_invalid_deadlines_are_rejected(self):
        self.assertEqual(parse_health(None), DEFAULTS)
        self.assertEqual(parse_health({"probe_failures": "3"})["probe_failures"], 3)
        for key, value in (
            ("watchdog_timeout", float("nan")),
            ("probe_timeout", 0),
            ("probe_failures", 1.5),
            ("command_timeout", -1),
        ):
            with self.subTest(key=key), self.assertRaises(ValueError):
                parse_health({key: value})
