from pagermaid.config import Config
from pagermaid.utils import lang
from pagermaid.utils.bot_utils import log


def sender_lines(user, *, bot_field, extra_field, extra_label):
    if user is None or not hasattr(user, bot_field):
        return []
    lines = []
    if getattr(user, bot_field):
        lines.append(f"is_bot: {lang('id_is_bot_yes')}")
    if hasattr(user, "first_name"):
        if user.first_name is None:
            lines.append(f"**{lang('id_da')}**")
        else:
            lines.append(f"first_name: `{user.first_name}`")
    if getattr(user, "last_name", None):
        lines.append(f"last_name: `{user.last_name}`")
    if getattr(user, "username", None):
        lines.append(f"username: @{user.username}")
    extra = getattr(user, extra_field, None)
    if extra:
        lines.append(f"{extra_label}: `{extra}`")
    return lines


async def log_message(message, forward_reply, *, delete=None):
    if not Config.LOG:
        await message.edit(lang("uslog_log_disable"))
        return
    if not await forward_reply(message, Config.LOG_ID):
        if not message.arguments:
            return await message.edit(lang("arg_error"))
        await log(message.arguments)
    if delete is None:
        await message.edit(lang("uslog_success"))
    else:
        await delete()


def repeat_count(arguments):
    try:
        count = int(arguments) if arguments != "" else 1
    except ValueError:
        return 0, "re_arg_error"
    if count < 0:
        return 0, "re_arg_error"
    if count > 100:
        return 0, "re_too_big"
    return count, None
