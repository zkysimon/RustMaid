"""PagerMaid backup and recovery commands."""

import asyncio
import os  # noqa: F401 - legacy plugin export
import sys
import tarfile  # noqa: F401 - legacy plugin export
from contextlib import suppress
from pathlib import Path
from tempfile import TemporaryDirectory
from traceback import format_exc

from pagermaid.common._backup_archive import restore_archive, write_archive
from pagermaid.common._backup_document import download_document, get_backup_document
from pagermaid.common._backup_recovery import recover_download as _recover_download
from pagermaid.common._backup_recovery import write_backup as _write_backup
from pagermaid.common._file_worker import finish_file_operation
from pagermaid.config import Config
from pagermaid.enums import Message
from pagermaid.listener import listener
from pagermaid.utils import lang
from pagermaid.utils.bot_utils import upload_attachment
from pagermaid.version import pgm_telethon as _telethon

# Preserve the backend-specific names available to legacy plugins.
if _telethon:
    from io import BytesIO  # noqa: F401 - legacy plugin export

    from pagermaid.common._backup_document import MessageMediaDocument  # noqa: F401 - legacy plugin export

_backup_lock = asyncio.Lock()
pgm_backup_zip_name = "pagermaid_backup.tar.gz"


def make_tar_gz(output_filename, source_dirs: list):
    write_archive(output_filename, source_dirs)


def un_tar_gz(filename, dirs):
    try:
        restore_archive(filename, dirs)
    except Exception as error:  # noqa: BLE001 - return the established recovery error
        print(error, format_exc())
        return False
    return True


@listener(
    is_plugin=False, outgoing=True, command="backup", description=lang("backup_des")
)
async def backup(message: Message):
    await message.edit(lang("backup_process"))
    async with _backup_lock:
        await finish_file_operation(_write_backup, pgm_backup_zip_name)
        result = "backup_success"
        if Config.LOG:
            with suppress(Exception):
                if await upload_attachment(pgm_backup_zip_name, Config.LOG_ID, None):
                    result = "backup_success_channel"
    await message.edit(lang(result))


@listener(
    is_plugin=False,
    outgoing=True,
    command="recovery",
    need_admin=True,
    description=lang("recovery_des"),
)
async def recovery(message: Message):
    try:
        document = await get_backup_document(message)
        if document is None:
            return await message.edit(lang("recovery_file_error"))
        await message.edit(lang("recovery_down"))
        with TemporaryDirectory() as downloads:
            path = Path(downloads) / "backup.tar.gz"
            await download_document(message, document, path)
            await message.edit(lang("recovery_process"))
            if not path.is_file():
                return await message.edit(lang("recovery_file_not_found"))
            async with _backup_lock:
                await finish_file_operation(_recover_download, path)
    except Exception as error:  # noqa: BLE001 - return the established recovery error
        print(error, format_exc())
        return await message.edit(lang("recovery_file_error"))

    await message.edit(lang("recovery_success") + " " + lang("apt_reboot"))
    sys.exit(0)
