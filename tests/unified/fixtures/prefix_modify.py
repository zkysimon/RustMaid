"""A Modify plugin with a parent command, a subcommand and an ordinary SDK send."""

from telethon import events

from pagermaid.listener import listener

pages = []


@listener(command="tlbook", description="Open the Modify book")
async def book(context: events.NewMessage.Event):
    await context.edit("Modify book")


@book.sub_command(command="page", priority=12)
async def page(context: events.NewMessage.Event):
    match = context.pattern_match
    pages.append(
        (
            context.id,
            context.raw_text,
            context.message.message,
            match.string,
            match.group(0),
            match.groups(),
            context.arguments,
            tuple(context.parameter),
        )
    )
    await context.client.send_message(context.chat_id, "Modify page")
