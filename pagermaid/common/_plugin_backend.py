"""Pyrogram operations used by the plugin catalog, commands and reload lifecycle."""

from pyrogram.types import LinkPreviewOptions

from pagermaid_compat import prefixes

PROFILE_NAME = "PagerMaid"
INSTALL_COMMAND = ",apt install "


def command_prefix(message):
    text = getattr(message, "text", None) or getattr(message, "caption", None)
    if isinstance(text, str):
        if text.startswith("/"):
            return "/"  # Sudo commands use their own prefix.
        if prefix := prefixes.matched_prefix(text):
            return prefix
    return prefixes.preferred()


def reset_runtime(bot, scheduler):
    bot.dispatcher.remove_all_handlers()
    scheduler.remove_all_jobs()
    try:
        bot.cancel_all_listener()
    except RuntimeError:
        # Older pyromod versions mutate listening while iterating through it.
        for chat_id in tuple(getattr(bot, "listening", ())):
            bot.cancel_listener(chat_id)


async def get_reply(message):
    return message.reply_to_message


async def download_from_message(message):
    for candidate in (message.reply_to_message, message):
        document = getattr(candidate, "document", None)
        if (getattr(document, "file_name", None) or "").endswith(".py"):
            return await candidate.download()
    return None


def edit_options(mode):
    return {}


def preview_options():
    return {"link_preview_options": LinkPreviewOptions(is_disabled=True)}


def upload_destination(message):
    return message.chat.id, {"message_thread_id": message.message_thread_id}
