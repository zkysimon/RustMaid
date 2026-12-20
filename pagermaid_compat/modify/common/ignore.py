from pagermaid.common.ignore import ignore_groups_manager as ignore_groups_manager
from pagermaid.utils import Sub as Sub

from ..services import bot
from telethon.tl.types import Channel, Chat


def to_dict(entity):
    """Expose the same fields as the Modify group-management API."""
    if not entity:
        return {}
    return {"id": entity.id, "title": entity.title, "type": type(entity).__name__}


async def get_group_list():
    try:
        groups = []
        for dialog in await bot.get_dialogs_list():
            entity = dialog.entity
            if type(entity) is Chat or (
                type(entity) is Channel and not entity.broadcast
            ):
                groups.append(to_dict(entity))
        return groups
    except BaseException:  # noqa: BLE001 - keep the upstream empty-list fallback
        return []
