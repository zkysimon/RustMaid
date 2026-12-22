from pagermaid import bot
from pagermaid.listener import listener
from telethon import events

command_event = None


@listener(command="original", ignore_edited=True)
async def command(event):
    global command_event
    assert isinstance(event, events.NewMessage.Event)
    assert event.pattern_match.groups() == ("!!", "payload")
    assert event.arguments == "payload"
    assert vars(event.message)["_pagermaid_match"] == ("!!", "renamed")
    command_event = event


@bot.on(events.NewMessage())
async def ordinary(event):
    assert event is command_event
    assert not hasattr(event, "_pagermaid_match")
    assert "_pagermaid_match" not in vars(event.message)
