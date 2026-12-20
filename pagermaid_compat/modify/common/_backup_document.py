"""Telethon transport for a replied-to backup document."""

from telethon.tl.types import MessageMediaDocument


async def get_backup_document(message):
    reply = await message.get_reply_message()
    if reply and isinstance(reply.media, MessageMediaDocument):
        document = reply.media.document
        for attribute in document.attributes:
            if ".tar.gz" in (getattr(attribute, "file_name", None) or ""):
                return document
    return None


async def download_document(message, document, destination):
    await message.client.download_file(document, str(destination))
