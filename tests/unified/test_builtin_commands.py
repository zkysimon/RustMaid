"""Canonical commands with the deployed SDK types and an offline Telegram client."""

import sys
import unittest
from io import BytesIO
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, call, patch

import yaml
from PIL import Image
from pyrogram import enums, errors, raw, types

from tests.commands.offline import CommandEnvironment, event, history

ROOT = Path(__file__).resolve().parents[2]


class UnifiedBuiltins(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.env = CommandEnvironment(ROOT, "pyro")
        self.env.__enter__()
        self.addCleanup(self.env.__exit__, None, None, None)
        self.account = self.env.commands["account"]
        self.client = AsyncMock()

    def test_single_registration_and_translations(self):
        catalogs = [
            yaml.safe_load(p.read_text(encoding="utf-8"))
            for p in (ROOT / "languages/built-in").glob("*.yml")
        ]
        for name in ("username", "name", "pfp", "rmpfp", "bio", "connection"):
            options = self.env.registrations[name,]
            self.assertFalse(options["is_plugin"])
            self.assertFalse(options.get("need_admin", False))
            self.assertTrue(options.get("outgoing", True))
            for catalog in catalogs:
                self.assertTrue(catalog[options["description"]])
        for catalog in catalogs:
            self.assertTrue(catalog["pfp_set"])

    async def test_username_and_name_set_clear_and_errors(self):
        message = event(parameter=["handle"])
        await self.account.username(self.client, message)
        self.client.set_username.assert_awaited_once_with("handle")
        message.parameter = []
        await self.account.username(self.client, message)
        self.client.set_username.assert_awaited_with("")
        self.env.bot.log.assert_awaited_with("username_cancel")
        message.parameter = ["two", "words"]
        await self.account.username(self.client, message)
        message.edit.assert_awaited_with("error_prefixarg_error")
        self.assertEqual(self.client.set_username.await_count, 2)
        message.parameter = ["handle"]
        for error, key in (
            (errors.UsernameInvalid, "username_vaild"),
            (errors.UsernameOccupied, "username_exist"),
            (errors.UsernameNotModified, "username_exist"),
        ):
            self.client.set_username.side_effect = error()
            await self.account.username(self.client, message)
            message.edit.assert_awaited_with("error_prefix" + key)
        for args, last in ((["Ada", "Lovelace"], "Lovelace"), (["Ada"], " ")):
            message.parameter = args
            await self.account.name(self.client, message)
            self.client.update_profile.assert_awaited_with(
                first_name="Ada", last_name=last
            )
            message.edit.assert_awaited_with("name_set")
        self.client.update_profile.side_effect = errors.FirstnameInvalid()
        await self.account.name(self.client, message)
        message.edit.assert_awaited_with("error_prefixname_vaild")
        for args in ([], ["a", "b", "c"]):
            message.parameter = args
            await self.account.name(self.client, message)
            message.edit.assert_awaited_with("error_prefixarg_error")

    async def test_bio_preserves_raw_arguments_and_empty_bio(self):
        for about in ("a  biography\non two lines", ""):
            message = event(arguments=about)
            await self.account.bio(self.client, message)
            self.client.update_profile.assert_awaited_with(bio=about)
            message.edit.assert_awaited_with("bio_set")
        self.env.bot.log.assert_awaited_with("bio_cancel")
        self.client.update_profile.side_effect = errors.AboutTooLong()
        await self.account.bio(self.client, message)
        message.edit.assert_awaited_with("error_prefixbio_too_lang")

    async def test_profile_photo_accepts_photo_and_image_document_and_honors_protection(
        self,
    ):
        self.env.config.SILENT = False
        reply = SimpleNamespace(
            media=True,
            has_protected_content=False,
            chat=SimpleNamespace(has_protected_content=False),
            photo=object(),
            document=None,
        )
        message = event(reply_to_message=reply)
        images = []

        async def capture(photo):
            self.assertIsInstance(photo, types.InputChatPhotoStatic)
            images.append(photo.photo.read())

        self.client.set_profile_photo.side_effect = capture
        self.client.download_media.side_effect = lambda *a, **kw: BytesIO(b"image")
        await self.account.pfp(self.client, message)
        reply.photo = None
        reply.document = SimpleNamespace(mime_type="image/png")
        await self.account.pfp(self.client, message)
        self.assertEqual(images, [b"image", b"image"])
        self.client.download_media.assert_awaited_with(reply, in_memory=True)
        self.assertEqual(
            message.edit.await_args_list, [call("pfp_process"), call("pfp_set")] * 2
        )
        for protected in (reply, reply.chat):
            protected.has_protected_content = True
            await self.account.pfp(self.client, message)
            message.edit.assert_awaited_with("re_forbidden")
            protected.has_protected_content = False
        self.assertEqual(self.client.download_media.await_count, 2)
        for error, key in (
            (errors.PhotoCropSizeSmall, "pfp_e_size"),
            (errors.ImageProcessFailed, "pfp_e_img"),
            (errors.PhotoExtInvalid, "pfp_e_notp"),
        ):
            self.client.set_profile_photo.side_effect = error()
            await self.account.pfp(self.client, message)
            message.edit.assert_awaited_with("error_prefix" + key)
        reply.document.mime_type = "application/pdf"
        await self.account.pfp(self.client, message)
        message.edit.assert_awaited_with("error_prefixpfp_e_notp")
        message.reply_to_message = None
        await self.account.pfp(self.client, message)
        message.edit.assert_awaited_with("error_prefixpfp_e_notp")

    async def test_remove_profile_photos_and_connection_use_the_same_client(self):
        photo_ids = list(range(105))
        deleted = []
        requested_limits = []

        async def invoke(request):
            if isinstance(request, raw.functions.photos.GetUserPhotos):
                self.assertEqual(
                    (request.user_id.user_id, request.offset, request.max_id),
                    (77, 0, 0),
                )
                requested_limits.append(request.limit)
                return SimpleNamespace(
                    photos=[
                        SimpleNamespace(id=i, access_hash=i + 1, file_reference=b"ref")
                        for i in photo_ids[: request.limit or None]
                    ]
                )
            if isinstance(request, raw.functions.photos.DeletePhotos):
                self.assertTrue(
                    all(
                        p.access_hash == p.id + 1 and p.file_reference == b"ref"
                        for p in request.id
                    )
                )
                deleted.extend(p.id for p in request.id)
                return
            self.assertIsInstance(request, raw.functions.help.GetNearestDc)
            return SimpleNamespace(country="US", this_dc=2, nearest_dc=4)

        self.client.resolve_peer.return_value = raw.types.InputPeerUser(
            user_id=77, access_hash=1
        )
        self.client.invoke.side_effect = invoke
        for args, limit in (("", 1), ("invalid", 1), (" 3 ", 3), ("all", 0), ("0", 0)):
            count = limit or len(photo_ids)
            requested_limits.clear()
            deleted.clear()
            message = event(from_user=SimpleNamespace(id=77), arguments=args)
            await self.account.rmpfp(self.client, message)
            self.assertEqual(requested_limits, [limit])
            self.assertEqual(deleted, photo_ids[:count])
            self.client.resolve_peer.assert_awaited_with(77)
            message.edit.assert_awaited_with(f"`rmpfp_p{count} rmpfp_l`")
        await self.env.commands["status"].connection(self.client, message)
        self.assertIn("connection_country: `US`", message.edit.await_args.args[0])
        self.assertIn("connection_dc: `2`", message.edit.await_args.args[0])
        self.assertIn("connection_nearest_dc: `4`", message.edit.await_args.args[0])

    async def test_dash_profile_resolves_forwarded_channels_and_hidden_senders(self):
        channel = types.Chat(
            id=-1000000000123,
            type=enums.ChatType.CHANNEL,
            title="News",
            description="Bulletins",
            members_count=15,
        )
        reply = event(id=12, forward_origin=SimpleNamespace(chat=channel))
        message = event(reply_to_message=reply, text="-profile")
        self.client.get_chat.return_value = channel
        await self.account.profile(self.client, message)
        self.client.get_chat.assert_awaited_once_with(channel.id)
        summary = message.edit.await_args.args[0]
        for value in ("News", "Bulletins", "15", "`123`", "profile_channel"):
            self.assertIn(value, summary)
        reply.forward_origin = SimpleNamespace(sender_user_name="hidden")
        await self.account.profile(self.client, message)
        message.edit.assert_awaited_with("error_prefixprofile_e_hidden")
        self.client.get_chat.assert_awaited_once()

    async def test_dash_profile_keeps_bio_common_chats_and_resized_avatar(self):
        chat = types.Chat(
            id=55,
            type=enums.ChatType.PRIVATE,
            first_name="Name",
            bio="About",
            common_chats=3,
        )
        chat.photo = SimpleNamespace(big_file_id="avatar")
        self.client.get_chat.return_value = chat
        image = BytesIO()
        with Image.new("RGB", (600, 200)) as picture:
            picture.save(image, format="JPEG")
        image.seek(0)
        self.client.download_media.return_value = image
        captured = {}

        async def send(chat_id, file, **kwargs):
            with Image.open(file) as picture:
                captured["size"] = picture.size
            captured.update(kwargs)

        self.client.send_photo.side_effect = send
        message = event(parameter=["55"], text="-profile 55")
        await self.account.profile(self.client, message)
        self.client.get_chat.assert_awaited_once_with(55)
        self.assertEqual(captured["size"], (300, 100))
        self.assertIn("About", captured["caption"])
        self.assertIn("**profile_gic:** 3", captured["caption"])

    async def test_dash_block_and_unblock_keep_the_private_chat_target_rules(self):
        chat = SimpleNamespace(id=55, type=enums.ChatType.PRIVATE)
        message = event(chat=chat, text="-block", entities=[])
        self.client.block_user.return_value = True
        await self.account.block_user(self.client, message)
        self.client.block_user.assert_awaited_once_with(55)
        message.safe_delete.assert_awaited_once()
        message.text = "-unblock"
        await self.account.unblock_user(self.client, message)
        self.client.unblock_user.assert_not_awaited()
        message.edit.assert_awaited_with("error_prefixarg_error")
        message.reply_to_message = SimpleNamespace(from_user=SimpleNamespace(id=56))
        await self.account.unblock_user(self.client, message)
        self.client.unblock_user.assert_awaited_once_with(56)

    async def test_dash_prune_notification_and_reply_boundary(self):
        module = self.env.commands["prune"]
        message = event(text="-prune", topic=None, id=13, reply_to_message=event(id=10))
        items = [
            SimpleNamespace(id=i, from_user=SimpleNamespace(is_self=True))
            for i in (13, 12, 11, 10)
        ]
        self.client.get_chat_history = lambda *a, **kw: history(items)
        self.client.search_messages = lambda *a, **kw: history([])
        prune_helpers = sys.modules["pagermaid.common._prune"]
        with patch.object(prune_helpers, "sleep", new_callable=AsyncMock):
            await module.prune(self.client, message)
            self.client.delete_messages.assert_awaited_with(
                message.chat.id, [13, 12, 11, 10]
            )
            self.assertIn("3 / 3", self.client.send_message.await_args.args[1])
            message.text = "-selfprune"
            await module.self_prune(self.client, message)
            self.client.delete_messages.assert_awaited_with(
                message.chat.id, [13, 12, 11]
            )

    async def test_dash_id_includes_forward_metadata_and_the_sender_language(self):
        peer = types.User(id=66, first_name="Peer", language_code="ja")
        chat = types.Chat(id=-31, type=enums.ChatType.GROUP, title="Group")
        reply = event(
            id=15,
            from_user=peer,
            sender_chat=None,
            forward_from_chat=None,
            forward_from=peer,
            forward_sender_name=None,
            forward_date="2026-01-01",
        )
        message = event(text="-id", chat=chat, reply_to_message=reply, topic=None)
        await self.env.commands["message"].userid(message)
        result = message.edit.await_args.args[0]
        self.assertIn("title: `Group`", result)
        self.assertIn("lang_code: `ja`", result)
        self.assertIn("date: `2026-01-01`", result)
