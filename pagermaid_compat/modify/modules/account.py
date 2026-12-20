# ruff: noqa: F401 -- Public Modify imports for third-party plugins.
"""Profile helpers for plugins passing native Telethon entities."""

from io import BytesIO
from typing import Optional, Union

from pagermaid.common._profile_text import clean_name, yes_no
from pagermaid.utils import lang
from PIL import Image
from telethon.errors import ImageProcessFailedError, PhotoCropSizeSmallError
from telethon.errors.rpcerrorlist import (
    AboutTooLongError,
    FirstNameInvalidError,
    PhotoExtInvalidError,
    UsernameInvalidError,
    UsernameNotModifiedError,
    UsernameOccupiedError,
)
from telethon.tl.functions.account import UpdateProfileRequest, UpdateUsernameRequest
from telethon.tl.functions.channels import GetFullChannelRequest
from telethon.tl.functions.contacts import BlockRequest, UnblockRequest
from telethon.tl.functions.photos import (
    DeletePhotosRequest,
    GetUserPhotosRequest,
    UploadProfilePhotoRequest,
)
from telethon.tl.functions.users import GetFullUserRequest
from telethon.tl.types import (
    Channel,
    InputPhoto,
    MessageEntityMentionName,
    MessageMediaPhoto,
    User,
)

from .._shared import shared_exports
from ..enums import Message
from ..utils.bot_utils import log

__getattr__, __dir__ = shared_exports("pagermaid.modules.account", globals())


async def get_user_profile_caption(context: "Message", target_entity: "User") -> str:
    full_info = await context.client(GetFullUserRequest(target_entity))
    target_user = full_info.users[0]
    target_user_full = full_info.full_user

    user_type = "Bot" if target_user.bot else lang("profile_user")
    username_system = (
        f"@{target_user.username}" if target_user.username else lang("profile_noset")
    )
    first_name = clean_name(target_user.first_name) if target_user.first_name else ""
    last_name = (
        clean_name(target_user.last_name)
        if target_user.last_name
        else lang("profile_noset")
    )
    biography = target_user_full.about or lang("profile_nobio")
    common_chats_count = target_user_full.common_chats_count
    verified = yes_no(target_user.verified)
    restricted = yes_no(target_user.restricted)

    return (
        f"**👤 {lang('profile_name')}:**\n"
        f"**{lang('profile_username')}:** {username_system}\n"
        f"**ID:** `{target_user.id}`\n"
        f"**{lang('profile_fname')}:** [{first_name}](tg://user?id={target_user.id})\n"
        f"**{lang('profile_lname')}:** {last_name}\n"
        f"**{lang('profile_bio')}:** {biography}\n"
        f"**{lang('profile_gic')}:** {common_chats_count}\n"
        f"**{lang('profile_verified')}:** {verified}\n"
        f"**{lang('profile_restricted')}:** {restricted}\n"
        f"**{lang('profile_type')}:** {user_type}\n"
    )


async def get_channel_profile_caption(
    context: "Message", target_entity: "Channel"
) -> str:
    full_info = await context.client(GetFullChannelRequest(channel=target_entity))
    channel = full_info.chats[0]
    channel_full = full_info.full_chat

    entity_type = (
        lang("profile_group") if channel.megagroup else lang("profile_channel")
    )
    username_system = (
        f"@{channel.username}" if channel.username else lang("profile_noset")
    )
    description = channel_full.about or lang("profile_noset")
    members_count = channel_full.participants_count
    verified = yes_no(channel.verified)
    restricted = yes_no(channel.restricted)

    return (
        f"**🏢 {lang('profile_entity_info')}:**\n"
        f"**{lang('profile_username')}:** {username_system}\n"
        f"**ID:** `{channel.id}`\n"
        f"**{lang('profile_title')}:** {channel.title}\n"
        f"**{lang('profile_type')}:** {entity_type}\n"
        f"**{lang('profile_bio')}:** {description}\n"
        f"**{lang('profile_members')}:** {members_count}\n"
        f"**{lang('profile_verified')}:** {verified}\n"
        f"**{lang('profile_restricted')}:** {restricted}"
    )


async def download_profile_photo(
    context: "Message", target_entity: Union["User", "Channel"]
) -> Optional["BytesIO"]:
    """Return a named, rewound JPEG stream, keeping small photos byte-for-byte."""
    data = await context.client.download_profile_photo(
        target_entity, file=bytes, download_big=True
    )
    if not data:
        return None
    output = BytesIO(data)
    output.name = "profile_photo.jpg"
    try:
        with Image.open(BytesIO(data)) as image:
            if image.width > 300:
                size = (300, max(1, image.height * 300 // image.width))
                with image.resize(size, Image.Resampling.BICUBIC) as resized:
                    encoded = BytesIO()
                    resized.convert("RGB").save(encoded, format="JPEG", quality=85)
                    output = encoded
                    output.name = "profile_photo.jpg"
    except (OSError, ValueError):
        pass
    output.seek(0)
    return output
