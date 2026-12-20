import contextlib
from io import BytesIO
from os import remove

from PIL import Image
from pyrogram.enums import ChatType, MessageEntityType
from pyrogram.errors import (
    AboutTooLong,
    FirstnameInvalid,
    ImageProcessFailed,
    PeerIdInvalid,
    PhotoCropSizeSmall,
    PhotoExtInvalid,
    UsernameInvalid,
    UsernameNotModified,
    UsernameNotOccupied,
    UsernameOccupied,
)
from pyrogram.raw.functions.photos import DeletePhotos, GetUserPhotos
from pyrogram.raw.types import InputPhoto
from pyrogram.types import InputChatPhotoStatic, LinkPreviewOptions, User
from pyrogram.utils import get_channel_id

from pagermaid.common._plugin_backend import command_prefix
from pagermaid.common._profile_text import clean_name, profile_error, yes_no
from pagermaid.config import Config
from pagermaid.enums import Client, Message
from pagermaid.listener import listener
from pagermaid.utils import lang
from pagermaid.utils.bot_utils import log


@listener(
    is_plugin=False,
    command="username",
    description=lang("username_des"),
    parameters="<username>",
)
async def username(client: Client, message: Message):
    if len(message.parameter) > 1:
        return await message.edit(profile_error("arg_error"))
    requested = message.parameter[0] if message.parameter else ""
    try:
        await client.set_username(requested)
    except (UsernameOccupied, UsernameNotModified):
        return await message.edit(profile_error("username_exist"))
    except UsernameInvalid:
        return await message.edit(profile_error("username_vaild"))
    await message.edit(lang("username_set"))
    await log(
        f"{lang('username_whatset')}`{requested}`"
        if requested
        else lang("username_cancel")
    )


@listener(
    is_plugin=False,
    command="name",
    description=lang("name_des"),
    parameters="<first name> <last name>",
)
async def name(client: Client, message: Message):
    if not 1 <= len(message.parameter) <= 2:
        return await message.edit(profile_error("arg_error"))
    first, *rest = message.parameter
    last = rest[0] if rest else " "
    try:
        await client.update_profile(first_name=first, last_name=last)
    except FirstnameInvalid:
        return await message.edit(profile_error("name_vaild"))
    await message.edit(lang("name_set"))
    await log(f"{lang('name_whatset')}`{' '.join(message.parameter)}`.")


@listener(is_plugin=False, command="pfp", description=lang("pfp_des"))
async def pfp(client: Client, message: Message):
    reply = message.reply_to_message
    if not Config.SILENT:
        await message.edit(lang("pfp_process"))
    if (
        reply
        and reply.media
        and (
            reply.has_protected_content
            or getattr(reply.chat, "has_protected_content", False)
            or message.chat.has_protected_content
        )
    ):
        return await message.edit(lang("re_forbidden"))
    if not reply or not (
        reply.photo
        or (reply.document and (reply.document.mime_type or "").startswith("image/"))
    ):
        return await message.edit(profile_error("pfp_e_notp"))
    image = await client.download_media(reply, in_memory=True)
    if not image:
        return await message.edit(profile_error("pfp_e_notp"))
    with image:
        try:
            await client.set_profile_photo(photo=InputChatPhotoStatic(photo=image))
        except PhotoCropSizeSmall:
            return await message.edit(profile_error("pfp_e_size"))
        except ImageProcessFailed:
            return await message.edit(profile_error("pfp_e_img"))
        except PhotoExtInvalid:
            return await message.edit(profile_error("pfp_e_notp"))
    await message.edit(lang("pfp_set"))


@listener(
    is_plugin=False, command="bio", description=lang("bio_des"), parameters="<string>"
)
async def bio(client: Client, message: Message):
    about = message.arguments
    try:
        await client.update_profile(bio=about)
    except AboutTooLong:
        return await message.edit(profile_error("bio_too_lang"))
    await message.edit(lang("bio_set"))
    await log(f"{lang('bio_whatset')}`{about}`." if about else lang("bio_cancel"))


@listener(
    is_plugin=False,
    command="rmpfp",
    description=lang("rmpfp_des"),
    parameters=f"<{lang('int')}>",
)
async def rmpfp(client: Client, message: Message):
    selection = message.arguments.strip()
    sender = message.from_user or message.sender_chat
    if not sender:
        return await message.edit(profile_error("arg_error"))
    peer = await client.resolve_peer(sender.id)
    if selection == "all":
        limit = 0
    elif selection.isdecimal():
        limit = int(selection)
    else:
        limit = 1

    # Preserve Modify's GetUserPhotos limit (including zero for "all") and
    # delete exactly the photos Telegram selected in that response.
    result = await client.invoke(
        GetUserPhotos(user_id=peer, offset=0, max_id=0, limit=limit)
    )
    photos = [
        InputPhoto(id=p.id, access_hash=p.access_hash, file_reference=p.file_reference)
        for p in result.photos
    ]
    await client.invoke(DeletePhotos(id=photos))
    await message.edit(f"`{lang('rmpfp_p')}{len(photos)} {lang('rmpfp_l')}`")


def _modify_contact(message, blocked):
    reply = message.reply_to_message
    if reply and (sender := reply.from_user or reply.sender_chat):
        return sender.id
    if message.parameter:
        argument = message.parameter[0]
        if argument.isdecimal():
            return int(argument)
        if (
            message.entities
            and message.entities[0].type == MessageEntityType.TEXT_MENTION
        ):
            return message.entities[0].user.id
    if blocked and message.chat.type in (ChatType.PRIVATE, ChatType.BOT):
        return message.chat.id
    return None


async def _set_blocked(client, message, *, blocked):
    action = "block" if blocked else "unblock"
    if len(message.parameter) > 1:
        await message.edit(profile_error("arg_error"))
        return
    modify = command_prefix(message) == "-"
    user = _modify_contact(message, blocked) if modify else message.obtain_user()
    if not Config.SILENT:
        message = await message.edit(lang(f"{action}_process"))
    if not user:
        return await message.edit(profile_error("arg_error"))
    operation = client.block_user if blocked else client.unblock_user
    with contextlib.suppress(Exception):
        if await operation(user):
            await message.edit(f"{lang(f'{action}_success')} `{user}`")
            if modify and blocked and user == message.chat.id:
                await message.safe_delete()
            return
    await message.edit(f"`{user}` {lang(f'{action}_exist')}")


def _full_profile_caption(chat):
    username = f"@{chat.username}" if chat.username else lang("profile_noset")
    private = chat.type in (ChatType.PRIVATE, ChatType.BOT)
    if private:
        title = "👤 " + lang("profile_name")
        first = clean_name(chat.first_name or "")
        last = clean_name(chat.last_name) if chat.last_name else lang("profile_noset")
        fields = [
            (lang("profile_username"), username),
            ("ID", f"`{chat.id}`"),
            (lang("profile_fname"), f"[{first}](tg://user?id={chat.id})"),
            (lang("profile_lname"), last),
            (lang("profile_bio"), chat.bio or lang("profile_nobio")),
            (lang("profile_gic"), chat.common_chats),
        ]
    else:
        title = "🏢 " + lang("profile_entity_info")
        kind = "profile_channel" if chat.type == ChatType.CHANNEL else "profile_group"
        entity_id = (
            abs(chat.id) if chat.type == ChatType.GROUP else get_channel_id(chat.id)
        )
        fields = [
            (lang("profile_username"), username),
            ("ID", f"`{entity_id}`"),
            (lang("profile_title"), chat.title),
            (lang("profile_type"), lang(kind)),
            (lang("profile_bio"), chat.description or lang("profile_noset")),
            (lang("profile_members"), chat.members_count),
        ]
    fields.extend(
        (
            (
                lang("profile_verified"),
                yes_no(
                    chat.verification_status and chat.verification_status.is_verified
                ),
            ),
            (lang("profile_restricted"), yes_no(chat.is_restricted)),
        )
    )
    if private:
        fields.append(
            (
                lang("profile_type"),
                "Bot" if chat.type == ChatType.BOT else lang("profile_user"),
            )
        )
    return f"**{title}:**\n" + "\n".join(
        f"**{label}:** {value}" for label, value in fields
    )


def _prepare_profile_photo(image):
    """Keep small avatars intact and resize large ones as the Modify command did."""
    with (
        contextlib.suppress(OSError, ValueError),
        Image.open(BytesIO(image.getvalue())) as picture,
    ):
        if picture.width > 300:
            dims = (300, max(1, picture.height * 300 // picture.width))
            with (
                picture.resize(dims, Image.Resampling.BICUBIC) as small,
                BytesIO() as jpeg,
            ):
                small.convert("RGB").save(jpeg, format="JPEG", quality=85)
                image.seek(0)
                image.write(jpeg.getbuffer())
                image.truncate()
    image.name = "profile_photo.jpg"
    image.seek(0)


async def _full_profile(client, message):
    """The Modify profile includes forwarded senders, channels and the full biography."""
    if not Config.SILENT:
        await message.edit(lang("profile_process"))
    reply = message.reply_to_message
    if reply:
        origin = reply.forward_origin
        if origin:
            peer = (
                getattr(origin, "sender_user", None)
                or getattr(origin, "chat", None)
                or getattr(origin, "sender_chat", None)
            )
            if peer is None:
                return await message.edit(profile_error("profile_e_hidden"))
        else:
            peer = reply.from_user or reply.sender_chat
        if not peer:
            return await message.edit(profile_error("profile_e_no"))
        target = peer.id
    elif message.parameter:
        target = message.parameter[0]
    else:
        target = "me"
    try:
        if isinstance(target, str) and target.removeprefix("-").isdecimal():
            target = int(target)
        chat = await client.get_chat(target)
    except (
        TypeError,
        ValueError,
        OverflowError,
        PeerIdInvalid,
        UsernameInvalid,
        UsernameNotOccupied,
    ):
        return await message.edit(profile_error("arg_error"))
    if not chat:
        return await message.edit(profile_error("profile_e_no"))
    caption = _full_profile_caption(chat)
    if chat.photo:
        image = await client.download_media(chat.photo.big_file_id, in_memory=True)
        if image:
            with image:
                _prepare_profile_photo(image)
                # Preserve the text summary if Telegram rejects the photo.
                with contextlib.suppress(Exception):
                    await client.send_photo(
                        message.chat.id,
                        image,
                        caption=caption,
                        reply_to_message_id=reply.id if reply else None,
                        message_thread_id=message.message_thread_id,
                    )
                    return
    await message.edit(
        caption, link_preview_options=LinkPreviewOptions(is_disabled=True)
    )


@listener(
    is_plugin=False,
    command="profile",
    description=lang("profile_des"),
    parameters="<username / id>",
)
async def profile(client: Client, message: Message):
    """Queries profile of a user."""
    if command_prefix(message) == "-":
        return await _full_profile(client, message)
    if len(message.parameter) > 1:
        await message.edit(f"{lang('error_prefix')}{lang('arg_error')}")
        return
    if not Config.SILENT:
        message = await message.edit(lang("profile_process"))
    if message.reply_to_message:
        user = message.reply_to_message.from_user
        if not user:
            return await message.edit(f"{lang('error_prefix')}{lang('profile_e_no')}")
    else:
        if len(message.parameter) == 1:
            user = message.parameter[0]
            if user.isdigit():
                user = int(user)
        else:
            user = await client.get_me()
        if message.entities:
            entity = message.entities[0]
            kind = getattr(entity.type, "value", entity.type)
            if kind == "text_mention":
                user = entity.user
            elif kind == "phone_number" and message.parameter:
                user = int(message.parameter[0])
            else:
                return await message.edit(f"{lang('error_prefix')}{lang('arg_error')}")
        if not isinstance(user, User):
            try:
                user = await client.get_users(user)
            except PeerIdInvalid:
                return await message.edit(
                    f"{lang('error_prefix')}{lang('profile_e_nof')}"
                )
            except UsernameNotOccupied:
                return await message.edit(
                    f"{lang('error_prefix')}{lang('profile_e_nou')}"
                )
            except OverflowError:
                return await message.edit(
                    f"{lang('error_prefix')}{lang('profile_e_long')}"
                )
    user_type = "Bot" if user.is_bot else lang("profile_user")
    username_system = (
        f"@{user.username}" if user.username is not None else lang("profile_noset")
    )
    if not user.first_name:
        await message.edit(f"{lang('error_prefix')}{lang('profile_e_no')}")
        return
    first_name = clean_name(user.first_name)
    last_name = (
        clean_name(user.last_name)
        if user.last_name is not None
        else lang("profile_noset")
    )
    verified = yes_no(user.is_verified)
    restricted = yes_no(user.is_restricted)
    caption = (
        f"**{lang('profile_name')}:** \n"
        f"{lang('profile_username')}: {username_system} \n"
        f"ID: {user.id} \n"
        f"{lang('profile_fname')}: {first_name} \n"
        f"{lang('profile_lname')}: {last_name} \n"
        f"{lang('profile_verified')}: {verified} \n"
        f"{lang('profile_restricted')}: {restricted} \n"
        f"{lang('profile_type')}: {user_type} \n"
        f"[{first_name}](tg://user?id={user.id})"
    )
    photo = await client.download_media(user.photo.big_file_id) if user.photo else None
    reply_to = message.reply_to_message.id if message.reply_to_message else None
    if not photo:
        await message.edit(caption)
        return
    try:
        await client.send_photo(
            message.chat.id, photo, caption=caption, reply_to_message_id=reply_to
        )
        await message.delete()
    except TypeError:
        await message.edit(caption)
    finally:
        with contextlib.suppress(FileNotFoundError):
            remove(photo)


@listener(
    is_plugin=False,
    outgoing=True,
    command="block",
    need_admin=True,
    description=lang("block_des"),
    parameters="(username/uid/reply)",
)
async def block_user(client: Client, message: Message):
    return await _set_blocked(client, message, blocked=True)


@listener(
    is_plugin=False,
    outgoing=True,
    command="unblock",
    need_admin=True,
    description=lang("unblock_des"),
    parameters="<username/uid/reply>",
)
async def unblock_user(client: Client, message: Message):
    return await _set_blocked(client, message, blocked=False)
