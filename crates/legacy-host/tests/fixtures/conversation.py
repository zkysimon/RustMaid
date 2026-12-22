from pagermaid import bot
from telethon import TelegramClient, events, functions, types

@bot.on(events.NewMessage(pattern="^start$"))
async def wait_for_answer(event):
    assert isinstance(bot, TelegramClient) and isinstance(event, events.NewMessage.Event) and event.client is bot
    assert bot.is_connected() and not bot.disconnected.done()
    assert event.sender.first_name == "Owner" and isinstance(event.message.entities[0], types.MessageEntityBold)
    async with bot.conversation(event.chat_id, timeout=10) as conversation:
        state = await bot(functions.updates.GetStateRequest())
        assert isinstance(state, types.updates.State) and state.pts == 7
        assert (await conversation.get_response(event.id)).raw_text == "answer"
