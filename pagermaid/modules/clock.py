"""World clock command."""

from datetime import datetime

from pytz import country_names, country_timezones, timezone

from pagermaid.config import Config
from pagermaid.enums import Message
from pagermaid.listener import listener
from pagermaid.utils import lang


@listener(
    is_plugin=False,
    outgoing=True,
    command="time",
    description=lang("time_des"),
    parameters=lang("time_parameters"),
)
async def time(message: Message):
    country = (
        message.parameter[0].title() if len(message.parameter) == 1 else Config.REGION
    )
    zone = await get_timezone(country)
    label = country
    if zone is not None:
        label = country_names.get(country, country)
    elif country:
        if not message.parameter:
            await message.edit(lang("time_config"))
            return
        try:
            hours = max(-12, min(12, int(message.parameter[0])))
        except ValueError:
            await message.edit(lang("arg_error"))
            return
        # The IANA Etc/GMT names use the opposite sign from UTC offsets.
        zone = timezone(f"Etc/GMT{-hours:+d}" if hours else "Etc/GMT")
        label = f"UTC{hours:+d}" if hours else "UTC"

    now = datetime.now(zone)
    try:
        date_text = now.strftime(Config.DATE_FORM)
        time_text = now.strftime(Config.TIME_FORM)
    except (KeyError, ValueError, TypeError):
        date_text = now.strftime("%A %y/%m/%d")
        time_text = now.strftime("%H:%M")
    await message.edit(f"**{label} {lang('time_time')}：**\n`{date_text} {time_text}`")


async def get_timezone(target):
    """Return the first zone for a country code or localized country name."""
    if not target:
        return None
    code = target.upper()
    if code not in country_names:
        folded = target.casefold()
        code = next(
            (key for key, name in country_names.items() if name.casefold() == folded),
            None,
        )
    zones = country_timezones.get(code) if code else None
    return timezone(zones[0]) if zones else None
