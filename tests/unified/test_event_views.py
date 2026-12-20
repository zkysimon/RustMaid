"""Projection is per packet and shared by hooks from both dialects."""

import asyncio
import sys
import unittest
from types import ModuleType, SimpleNamespace
from unittest.mock import patch

from pagermaid_compat.context import EventViews


class EventViewTests(unittest.IsolatedAsyncioTestCase):
    async def test_concurrent_projections_parse_once_per_sdk(self):
        class Packet:
            pass

        counts = {"pyro": 0, "modify": 0}
        packet = Packet()

        async def parse(update, users, chats):
            self.assertIs(update, packet)
            counts["pyro"] += 1
            await asyncio.sleep(0)
            return "parsed", str

        primary = SimpleNamespace(
            dispatcher=SimpleNamespace(update_parsers={Packet: parse})
        )
        module = ModuleType("pagermaid_compat.transport")
        module.get_client = lambda bot: bot

        async def build(client, update, users, chats):
            self.assertIs(client, primary)
            self.assertIs(update, packet)
            counts["modify"] += 1
            await asyncio.sleep(0)
            return {"event": "projected"}

        module.prepare_events = build
        with patch.dict(sys.modules, {module.__name__: module}):
            with EventViews(primary, packet, {}, {}) as views:
                results = await asyncio.gather(
                    views.pyrogram(),
                    views.telethon(),
                    views.pyrogram(),
                    views.telethon(),
                )
                self.assertIs(results[0], results[2])
                self.assertIs(results[1], results[3])
        self.assertEqual(counts, {"pyro": 1, "modify": 1})
        self.assertFalse(views.active)
        self.assertIsNone(views.update)
