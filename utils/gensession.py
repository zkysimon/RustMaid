"""Generate a Telegram string session using the installed PagerMaid dependencies."""

import asyncio
from getpass import getpass

from pyrogram import Client
from pyrogram.errors import ApiIdInvalid, PhoneNumberInvalid


async def main():
    try:
        api_id = int(input("Telegram API ID: "))
    except ValueError as error:
        raise SystemExit("The API ID must be an integer.") from error
    api_hash = getpass("Telegram API hash: ").strip()
    if not api_hash:
        raise SystemExit("The API hash is required.")

    try:
        async with Client(
            "pagermaid", api_id=api_id, api_hash=api_hash, in_memory=True
        ) as client:
            session = await client.export_session_string()
            await client.send_message(
                "me", f"**PagerMaid** `STRING_SESSION`\n\n`{session}`"
            )
    except ApiIdInvalid as error:
        raise SystemExit("Telegram rejected the API ID and hash.") from error
    except PhoneNumberInvalid as error:
        raise SystemExit("Telegram rejected the phone number.") from error
    print("Your PagerMaid session is in Telegram Saved Messages.")


if __name__ == "__main__":
    asyncio.run(main())
