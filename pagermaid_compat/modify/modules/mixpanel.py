# ruff: noqa: F401 -- Public Modify imports for third-party plugins.
from telethon.tl.functions.messages import GetSponsoredMessagesRequest
from telethon.tl.types import InputPeerChannel
from telethon.tl.types.messages import SponsoredMessages, SponsoredMessagesEmpty

from pagermaid.utils import logs

from .._shared import shared_exports
from ..enums import Client
from ..services import bot as userbot

__getattr__, __dir__ = shared_exports("pagermaid.modules.mixpanel", globals())


async def get_sponsored(
    bot: Client, channel: InputPeerChannel
) -> SponsoredMessages | SponsoredMessagesEmpty:
    result = await bot(GetSponsoredMessagesRequest(peer=channel))
    logs.debug(f"Get sponsored messages: {type(result)}")
    return result
