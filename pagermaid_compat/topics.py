"""Inherit the originating forum topic at the shared Pyrogram RPC boundary."""

from collections.abc import Mapping
from contextvars import ContextVar
from copy import copy
from functools import wraps
from typing import NamedTuple

from pyrogram import raw


class ForumTopic(NamedTuple):
    channel_id: int
    topic_id: int
    message_id: int | None


current_topic: ContextVar[ForumTopic | None] = ContextVar(
    "pagermaid_forum_topic", default=None
)

_MESSAGE_UPDATES = (
    raw.types.UpdateNewMessage,
    raw.types.UpdateNewChannelMessage,
    raw.types.UpdateEditMessage,
    raw.types.UpdateEditChannelMessage,
    raw.types.UpdateNewScheduledMessage,
)
_SENDS = (
    raw.functions.messages.SendMessage,
    raw.functions.messages.SendMedia,
    raw.functions.messages.SendMultiMedia,
    raw.functions.messages.SendInlineBotResult,
)
_CHANNEL_PEERS = (raw.types.InputPeerChannel, raw.types.InputPeerChannelFromMessage)


def topic_for_update(update, chats=()) -> ForumTopic | None:
    """Read only the packet's local forum/thread identifiers, without fetching a peer."""
    if isinstance(update, raw.types.UpdateShort):
        update = update.update
    if not isinstance(update, _MESSAGE_UPDATES):
        return None
    message = update.message
    if not isinstance(message, (raw.types.Message, raw.types.MessageService)):
        return None
    peer = message.peer_id
    if not isinstance(peer, raw.types.PeerChannel) or message.saved_peer_id is not None:
        return None

    if isinstance(message, raw.types.MessageService) and isinstance(
        message.action, raw.types.MessageActionTopicCreate
    ):
        topic_id = message.id
    else:
        header = message.reply_to
        if (
            not isinstance(header, raw.types.MessageReplyHeader)
            or not header.forum_topic
        ):
            return None
        topic_id = header.reply_to_top_id
        if topic_id is None:
            # Without a separate top ID, only a local message ID can name the root.
            if header.reply_to_peer_id is not None and header.reply_to_peer_id != peer:
                return None
            if header.reply_to_scheduled or header.reply_to_ephemeral:
                return None
            topic_id = header.reply_to_msg_id

    if topic_id is None or topic_id <= 1:  # General uses Telegram's ordinary send.
        return None
    if isinstance(chats, Mapping):
        chat = chats.get(peer.channel_id)
    else:
        chat = next((c for c in chats or () if c.id == peer.channel_id), None)
    if getattr(chat, "monoforum", False):
        return None
    # Scheduled message IDs belong to a separate namespace from delivered replies.
    message_id = (
        None if isinstance(update, raw.types.UpdateNewScheduledMessage) else message.id
    )
    return ForumTopic(peer.channel_id, topic_id, message_id)


def _route(query, topic):
    forward = isinstance(query, raw.functions.messages.ForwardMessages)
    if forward:
        if query.top_msg_id is not None:
            return query
        peer = query.to_peer
    elif isinstance(query, _SENDS):
        peer = query.peer
    else:
        # TL invoke wrappers contain a boxed request. Other methods can have a
        # string field named "query" (for instance inline bot searches).
        inner = getattr(query, "query", None)
        if isinstance(inner, raw.core.TLObject):
            routed = _route(inner, topic)
            if routed is not inner:
                query = copy(query)
                query.query = routed
        return query

    if not isinstance(peer, _CHANNEL_PEERS) or peer.channel_id != topic.channel_id:
        return query

    reply = query.reply_to
    if reply is None:
        # Layer 233 Pyrogram get_reply_to(message_thread_id=...) uses just this ID.
        reply = raw.types.InputReplyToMessage(reply_to_msg_id=topic.topic_id)
    elif (
        isinstance(reply, raw.types.InputReplyToMessage)
        and reply.top_msg_id is None
        and reply.reply_to_peer_id is None
        and reply.monoforum_peer_id is None
        and reply.reply_to_msg_id == topic.message_id
        and reply.reply_to_msg_id != topic.topic_id
    ):
        # A direct reply to this command can carry its known topic as a hint.
        reply = copy(reply)
        reply.top_msg_id = topic.topic_id
    else:
        return query

    query = copy(query)
    query.reply_to = reply
    if forward:
        query.top_msg_id = topic.topic_id
    return query


def install_topic_routing(primary):
    """Wrap the primary's bound invoke, preserving Pyrogram's sync/async bridge."""
    invoke = primary.invoke
    if getattr(invoke, "_pagermaid_topic_routing", False) is True:
        return

    @wraps(invoke)
    def routed_invoke(query, *args, **kwargs):
        topic = current_topic.get()
        if topic is not None:
            query = _route(query, topic)
        return invoke(query, *args, **kwargs)

    routed_invoke._pagermaid_topic_routing = True
    primary.invoke = routed_invoke
