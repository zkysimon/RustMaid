from pagermaid.enums import Message


def from_msg_get_sudo_id(message: Message) -> int:
    reply = message.reply_to_message
    if reply:
        return reply.from_user.id if reply.from_user else reply.sender_chat.id
    return message.chat.id


async def resolve_id(message):
    return from_msg_get_sudo_id(message)


async def describe_peer(client, peer_id):
    if peer_id > 0:
        user = await client.get_users(peer_id)
        if user.is_deleted:
            return True, None
        return False, user.mention()
    chat = await client.get_chat(peer_id)
    return False, chat.title
