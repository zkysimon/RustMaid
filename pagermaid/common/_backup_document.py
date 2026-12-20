"""Pyrogram transport for a replied-to backup document."""


async def get_backup_document(message):
    reply = message.reply_to_message
    if reply and reply.document and ".tar.gz" in (reply.document.file_name or ""):
        return reply
    return None


async def download_document(message, document, destination):
    await document.download(file_name=str(destination))
