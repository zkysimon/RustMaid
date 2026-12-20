"""PagerMaid module that contains utilities related to system status."""

import asyncio
import re
from collections import Counter
from getpass import getuser
from platform import python_version, uname
from shutil import disk_usage, which
from socket import gethostname
from subprocess import PIPE, Popen, TimeoutExpired
from sys import platform
from time import perf_counter, time

from pagermaid.common.status import get_status
from pagermaid.config import Config
from pagermaid.utils import execute, lang
from psutil import boot_time, disk_partitions, virtual_memory

DCs = {
    1: "149.154.175.50",
    2: "149.154.167.51",
    3: "149.154.175.100",
    4: "149.154.167.91",
    5: "91.108.56.130",
}


async def show_sysinfo(message, html_mode):
    """Retrieve system information via fastfetch or neofetch."""
    if not Config.SILENT:
        message = await message.edit(lang("sysinfo_loading"))
    if which("fastfetch"):
        result = await execute(
            "fastfetch --config none --logo none --pipe --structure title:separator:os:kernel:uptime:loadavg:packages:initsystem:shell:locale:processes:memory:swap:disk:netio"
        )
    elif platform == "win32":
        return await message.edit(await asyncio.to_thread(neofetch_win), parse_mode=html_mode)
    elif which("neofetch"):
        result = await execute("neofetch --config none --stdout")
    else:
        result = lang("sysinfo_not_found")
    await message.edit(f"`{result}`")


async def show_status(message, sdk_key, sdk_version):
    status_data = await get_status()
    system = uname()
    text = (
        f"**{lang('status_hint')}** \n"
        f"{lang('status_name')}: `{system.node}` \n"
        f"{lang('status_platform')}: `{platform}` \n"
        f"{lang('status_release')}: `{system.release}` \n"
        f"{lang('status_python')}: `{python_version()}` \n"
        f"{lang(sdk_key)}: `{sdk_version}` \n"
        f"{lang('status_pgm')}: `{status_data.version}`\n"
        f"{lang('status_cpu')}: `{status_data.process_cpu_percent}` / `{status_data.cpu_percent}`\n"
        f"{lang('status_ram')}: `{status_data.process_ram_percent}` / `{status_data.ram_percent}`\n"
        f"{lang('status_swap')}: `{status_data.swap_percent}`\n"
        f"{lang('status_uptime')}: `{status_data.run_time}`"
    )
    await message.edit(text)


async def show_stats(client, message, classify):
    progress = await message.edit(lang("stats_loading"))
    counts = Counter(classify(dialog) for dialog in await client.get_dialogs_list())
    lines = [
        f"**{lang('stats_hint')}** ",
        f"{lang('stats_dialogs')}: `{sum(counts.values())}` ",
    ]
    for kind in ("private", "group", "supergroup", "channel", "bot"):
        lines.append(f"{lang('stats_' + kind)}: `{counts[kind]}` ")
    await progress.edit("\n".join(lines).rstrip())


async def show_dc_times(message):
    lines = []
    for dc, address in DCs.items():
        if platform == "win32":
            output = await execute(f"ping -n 1 {address}")
            match = re.search(
                r"(?:Minimum|最短)\s*=\s*(\d+)ms", output or "", re.IGNORECASE
            )
            duration = match.group(1) if match else "0"
        else:
            output = await execute(f"ping -c 1 {address}")
            match = re.search(r"time[=<]\s*(\d+(?:\.\d+)?)\s*ms", output or "")
            duration = str(float(match.group(1))) if match else "0"
        lines.append(f"{lang(f'pingdc_{dc}')}: `{duration}ms`")
    await message.edit("\n".join(lines))


async def show_ping(message, request):
    start = perf_counter()
    await request
    received = perf_counter()
    progress = await message.edit("Pong!")
    edited = perf_counter()
    ping_ms = round((received - start) * 1000, 3)
    edit_ms = round((edited - received) * 1000, 3)
    await progress.edit(f"Pong!| PING: {ping_ms} | MSG: {edit_ms}")


def wmic(command: str):
    try:
        with Popen(command.split(), stdout=PIPE) as process:
            try:
                output, _ = process.communicate(timeout=5)
            except TimeoutExpired:
                process.kill()
                process.communicate()
                return []
    except FileNotFoundError:
        return r"WMIC.exe was not found... Make sure 'C:\Windows\System32\wbem' is added to PATH."
    return [
        line.strip()
        for line in output.decode("gbk", "ignore").splitlines()
        if line.strip()
    ]


def get_uptime():
    seconds = round(time() - boot_time())
    days, seconds = divmod(seconds, 86400)
    hours, seconds = divmod(seconds, 3600)
    minutes, seconds = divmod(seconds, 60)
    parts = []
    for unit, value in (
        ("day", days),
        ("hour", hours),
        ("minute", minutes),
        ("second", seconds),
    ):
        if value or parts or unit == "second":
            parts.append(f"{value} {unit}{'' if value == 1 else 's'}")
    if len(parts) == 1:
        return parts[0]
    return ", ".join(parts[:-1]) + " and " + parts[-1]


def readable(num, suffix="B"):
    """Convert Bytes into human-readable formats"""
    for unit in ["", "Ki", "Mi", "Gi", "Ti", "Pi", "Ei", "Zi"]:
        if abs(num) < 1024.0:
            return f"{num:3.1f}{unit}{suffix}"
        num /= 1024.0
    return f"{num:.1f}Yi{suffix}"


def get_ram():
    """Get RAM used/free/total"""
    ram = virtual_memory()
    used = readable(ram.used)
    total = readable(ram.total)

    percent_used = round(ram.used / ram.total * 100, 2)

    return f"{used} / {total} ({percent_used}%)"


def partitions():
    """Find the disk partitions on current OS"""
    parts = disk_partitions()
    listparts = []

    for g in parts:
        try:
            total, used, _ = disk_usage(g.device)
            percent_used = round(used / total * 100, 2)
            listparts.append(
                f"      {g.device[:2]} {readable(used)} / {readable(total)} ({percent_used}%)"
            )
        except PermissionError:
            continue

    return listparts


def neofetch_win():
    def value(command, *, first=False):
        rows = wmic(command)
        if isinstance(rows, list) and len(rows) > 1:
            return rows[1] if first else rows[-1]
        return "Unknown..."

    system = value("wmic os get Caption").replace("Microsoft ", "")
    manufacturer = value("wmic baseboard get Manufacturer")
    board = value("wmic baseboard get product")
    cpu = value("wmic cpu get name")
    gpu = value("wmic path win32_VideoController get name", first=True)
    disks = "\n".join(partitions())
    return (
        f"<code>{getuser()}@{gethostname()}\n---------\nOS: {system}\nUptime: {get_uptime()}\n"
        f"Motherboard: {manufacturer} ({board})\nCPU: {cpu}\nGPU: {gpu}\nMemory: {get_ram()}\n"
        f"Disk:\n{disks}</code>"
    )
