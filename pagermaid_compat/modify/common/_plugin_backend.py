"""Telethon operations used by the plugin catalog, commands and reload lifecycle."""

PROFILE_NAME = "PagerMaid-Modify"
INSTALL_COMMAND = "-apt install "


def reset_runtime(bot, scheduler):
    bot._event_builders.clear()
    scheduler.remove_all_jobs()


async def get_reply(message):
    return await message.get_reply_message()


def _has_plugin_document(message):
    document = getattr(getattr(message, "media", None), "document", None)
    return any(
        (getattr(attribute, "file_name", None) or "").endswith(".py")
        for attribute in (getattr(document, "attributes", None) or ())
    )


async def download_from_message(message):
    reply = await get_reply(message)
    if _has_plugin_document(reply):
        return await message.client.download_media(reply)
    if _has_plugin_document(message):
        return await message.download_media()
    return None


def edit_options(mode):
    return {"parse_mode": mode}


def preview_options():
    return {"link_preview": False}


def upload_destination(message):
    return message.chat_id, {"parse_mode": "html"}
