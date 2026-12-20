from ..enums import Message
from telethon.tl.types import Channel, User


async def from_msg_get_sudo_id(message: Message) -> int:
    if message.reply_to_msg_id:
        reply = await message.get_reply_message()
        if reply:
            return reply.sender_id
    return message.chat_id


resolve_id = from_msg_get_sudo_id


async def describe_peer(client, peer_id):
    entity = await client.get_entity(peer_id)
    if isinstance(entity, User):
        return entity.deleted, entity.first_name
    if isinstance(entity, Channel):
        return False, entity.title
    return False, None
