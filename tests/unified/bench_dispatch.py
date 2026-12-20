"""Time one decoded Telegram update through dispatch_packet and the registered callbacks.

With the combined SDK requirements installed, run from the repository root
    python build.py --native-only
    python tests/unified/bench_dispatch.py

Both modes run in the same offline application process. The linear reference
offers every registration in a precomputed priority/registration order, without
filtering on event kind or command. Both modes use identical SDK parsers,
filters, command wrappers, permissions and propagation.
Startup, registration, TL wire decoding, worker queues and network I/O are
outside the timer. Callback bodies only record what they receive.
"""

import argparse
import asyncio
import hashlib
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
from contextlib import AsyncExitStack
from importlib.machinery import EXTENSION_SUFFIXES
from itertools import count, islice
from operator import itemgetter
from pathlib import Path
from time import perf_counter_ns
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
TEXT = "ordinary conversation"
PAYLOAD = "one two"


def stage_and_run():
    sys.path.insert(0, str(ROOT / "tests/compat"))
    from compare import child_environment

    # The parent only stages files. No SDK or application code is imported
    # until the child has an empty working directory and a clean environment.
    with tempfile.TemporaryDirectory(prefix="pagermaid-bench-") as name:
        directory = Path(name).resolve()
        (directory / "data").mkdir()
        (directory / "plugins").mkdir()
        shutil.copyfile(ROOT / "config.gen.yml", directory / "data/config.yml")
        shutil.copytree(ROOT / "languages/built-in", directory / "languages/built-in")
        subprocess.run(
            [
                sys.executable,
                "-I",
                "-B",
                "-X",
                "utf8",
                str(Path(__file__).resolve()),
                "--instance",
                *sys.argv[1:],
            ],
            cwd=directory,
            env=child_environment(directory),
            check=True,
        )


def install_offline_guard(directory):
    blocked = []
    network = {
        "socket.connect",
        "socket.bind",
        "socket.sendto",
        "socket.sendmsg",
        "socket.getaddrinfo",
        "socket.gethostbyname",
        "socket.gethostbyaddr",
        "subprocess.Popen",
        "os.system",
        "os.exec",
        "os.posix_spawn",
        "os.spawn",
    }

    def guard(event, args):
        if event in network:
            blocked.append(event)
            raise RuntimeError(
                f"Unexpected external I/O during offline benchmark: {event}"
            )
        if event in {"open", "sqlite3.connect"} and isinstance(
            args[0], (str, bytes, os.PathLike)
        ):
            path = Path(os.fsdecode(args[0]))
            if ".session" in path.name.lower() and not path.resolve().is_relative_to(
                directory
            ):
                blocked.append(event)
                raise RuntimeError(
                    "Attempted to use a session outside the temporary directory"
                )

    sys.addaudithook(guard)
    return blocked


def register_callbacks(primary, view, seen):
    from pyrogram import filters
    from telethon import events

    from pagermaid.listener import listener as pyro_command
    from pagermaid_compat.modify.listener import listener as modify_command

    @pyro_command(command="benchpyro", ignore_edited=True)
    async def pyro_owner(message):
        seen.append(("pyro command", tuple(message.parameter)))

    @modify_command(command="benchmodify", ignore_edited=True)
    async def modify_owner(context):
        seen.append(("modify command", tuple(context.parameter)))

    text_filter = filters.incoming & filters.regex(r"^ordinary (.+)$")

    @primary.on_message(text_filter, group=10)
    async def pyro_text(client, message):
        seen.append(("pyro text", message.matches[0][1]))

    @primary.on_message(text_filter, group=10)
    async def shadowed(client, message):
        seen.append(("unexpected second Pyrogram callback in group", message.id))

    @view.on(events.NewMessage(incoming=True, pattern=r"^ordinary (.+)$"))
    async def modify_text(event):
        seen.append(("modify text", event.pattern_match[1]))

    @primary.on_user_status(group=10)
    async def pyro_status(client, user):
        seen.append(("pyro status", user.id))

    @view.on(events.UserUpdate())
    async def modify_status(event):
        seen.append(("modify status", event.user_id))

    async def missed(message):
        seen.append(("unexpected unrelated command", message.id))

    def add_noise(start, end):
        for index in range(start, end):
            register = (pyro_command, modify_command)[index % 2]
            register(command=f"benchmiss{index}", ignore_edited=True, priority=20)(
                missed
            )

    return add_noise


class AllSlots:
    """Fast linear reference. No packet selection, per-packet sorting or tuple allocation."""

    def __init__(self, records):
        # Router sorts stably by priority. Alternate kind records for the same
        # slot (e.g. new/new-listen) still represent a single registration.
        ordered = sorted(records, key=itemgetter(1))
        self.slots = tuple(dict.fromkeys(row[0] for row in ordered))
        self.noise = {
            slot
            for slot, _, _, kind, command, prefixes in ordered
            if kind == "new"
            and command.startswith("benchmiss")
            and ("," in prefixes or "-" in prefixes)
        }

    def match(self, kind, text):
        return self.slots


def plans(dispatcher, subscriptions, size):
    from _pagermaid_native import Router

    indexed = subscriptions.snapshot()
    if type(indexed[0]) is not Router:
        raise AssertionError("Expected the production compiled Router")
    # Compile the reference outside all timers using the actual registration
    # records. Subsequent dispatches differ only in the router in the snapshot.
    with patch.object(dispatcher, "Router", AllSlots):
        linear = subscriptions._compile()
    if linear[1:] != indexed[1:]:
        raise AssertionError(
            "The two modes did not compile identical dispatcher metadata"
        )
    full = linear[0].slots
    if set(full) != set(range(len(indexed[1]))):
        raise AssertionError("The reference must offer every callback slot")
    selected = indexed[0].match("new", TEXT)
    noise = linear[0].noise
    if len(noise) != size or not noise.isdisjoint(selected):
        raise AssertionError(f"Expected exactly {size} unrelated indexed owner routes")
    return {"indexed": indexed, "linear": linear}, (len(selected), len(full))


def cases():
    from offline import OWNER, PEER

    arguments = tuple(PAYLOAD.split())
    # (label, text or None for UpdateUserStatus, sender, expected sequence)
    return [
        (
            "Pyro owner command",
            f",benchpyro {PAYLOAD}",
            OWNER,
            [("pyro command", arguments)],
        ),
        (
            "Modify owner command",
            f"-benchmodify {PAYLOAD}",
            OWNER,
            [("modify command", arguments)],
        ),
        (
            "ordinary text",
            TEXT,
            PEER,
            [("pyro text", "conversation"), ("modify text", "conversation")],
        ),
        ("user status", None, PEER, [("pyro status", PEER), ("modify status", PEER)]),
    ]


def packet(telegram, number, text, sender):
    from offline import DATE, PEER
    from pyrogram import raw

    if text is None:
        update = raw.types.UpdateUserStatus(
            user_id=sender, status=raw.types.UserStatusOnline(expires=DATE + 300)
        )
    else:
        update = telegram.message(
            number, text, sender, raw.types.PeerUser(user_id=PEER)
        )
    envelope = telegram.envelope([update], number)
    return (
        envelope.updates[0],
        {user.id: user for user in envelope.users},
        {chat.id: chat for chat in envelope.chats},
    )


async def measure(primary, telegram, modes, seen, ids, args):
    from offline import PEER

    from pagermaid import services
    from pagermaid_compat.dispatcher import dispatch_packet

    subscriptions = primary.dispatcher._pagermaid_subscriptions

    async def batch(case, mode, numbers, *, timed=False):
        label, text, sender, expected = case
        packets = [packet(telegram, number, text, sender) for number in numbers]
        subscriptions.compiled = modes[mode]
        if subscriptions.snapshot() is not modes[mode]:
            raise AssertionError("The selected dispatch plan was invalidated")
        seen.clear()
        if timed:
            start = perf_counter_ns()
        for update, users, chats in packets:
            await dispatch_packet(primary, update, users, chats)
        if timed:
            elapsed = perf_counter_ns() - start
        if seen != expected * len(packets):
            raise AssertionError(
                f"{label} ({mode}): expected {expected} per update, got {seen!r}"
            )
        if timed:
            return elapsed / len(packets) / 1_000

    async def verify(checks):
        for case in checks:
            # Give each mode its own decode of the exact same input.
            number = next(ids)
            for mode in modes:
                await batch(case, mode, [number])

    # This synthetic listed peer has one explicit permission in the temporary
    # database. Both paths must enforce the same grant and rejection.
    services.sqlite["sudo_enable"] = True
    try:
        await verify(
            [
                (
                    "authorized Pyro sudo",
                    f"/pyro:benchpyro {PAYLOAD}",
                    PEER,
                    [("pyro command", tuple(PAYLOAD.split()))],
                ),
                ("denied Modify sudo", "/modify:benchmodify", PEER, []),
            ]
        )
    finally:
        services.sqlite["sudo_enable"] = False

    workloads = cases()
    await verify(workloads)
    for case in workloads:
        for mode in modes:
            await batch(case, mode, islice(ids, args.warmup))

    # Fresh IDs across batches avoid measuring message-ID cache hits. Verify
    # every batch again off the clock, and alternate which mode is timed first.
    samples = {case[0]: {mode: [] for mode in modes} for case in workloads}
    for repeat in range(args.repeat):
        for index, case in enumerate(workloads):
            order = (
                ("indexed", "linear")
                if (repeat + index) % 2 == 0
                else ("linear", "indexed")
            )
            for mode in order:
                sample = await batch(
                    case, mode, islice(ids, args.iterations), timed=True
                )
                samples[case[0]][mode].append(sample)
    subscriptions.compiled = modes["indexed"]
    return samples


async def instance(args):
    directory = Path.cwd().resolve()
    if (
        not sys.flags.isolated
        or directory == ROOT
        or directory != Path(os.environ["TMPDIR"]).resolve()
    ):
        raise RuntimeError(
            "Use the top-level command to stage a fresh temporary instance"
        )
    sys.path[:0] = [str(HERE), str(ROOT), str(ROOT / "tests/compat")]
    from offline import OWNER, PEER, Telegram
    from system_libraries import native_library_fixture

    async with AsyncExitStack() as stack:
        # Telethon probes the local SSL library on Linux during import.
        stack.enter_context(native_library_fixture("modify"))
        stack.enter_context(patch("socket.has_ipv6", False))
        blocked = install_offline_guard(directory)

        import _pagermaid_native
        import pyrogram
        import telethon

        from pagermaid import _runtime_backend, services
        from pagermaid.group_manager import Permission, add_permission_for_user
        from pagermaid_compat import dispatcher
        from pagermaid_compat.modify.services import bot as view
        from pagermaid_compat.transport import get_client

        primary = services.bot
        if not any(_pagermaid_native.__file__.endswith(s) for s in EXTENSION_SUFFIXES):
            raise AssertionError("Expected a compiled native extension")
        native_id = hashlib.sha256(
            Path(_pagermaid_native.__file__).read_bytes()
        ).hexdigest()[:12]
        dispatch_id = hashlib.sha256(
            Path(dispatcher.__file__).read_bytes()
        ).hexdigest()[:12]
        if (
            not isinstance(primary, pyrogram.Client)
            or view is primary
            or view is not get_client(primary)
        ):
            raise AssertionError(
                "Expected a Telethon view of the application's Pyrogram client"
            )
        stack.callback(primary.executor.shutdown)
        stack.callback(services.sqlite.close)
        stack.push_async_callback(services.client.aclose)
        _runtime_backend.prepare_loop(primary)
        await primary.storage.open()
        stack.push_async_callback(primary.storage.close)
        await primary.storage.is_bot(False)
        await primary.storage.user_id(OWNER)
        primary.me = pyrogram.types.User(
            client=primary,
            id=OWNER,
            first_name="Owner",
            is_self=True,
            is_bot=False,
        )
        # All entities come from the fixture. A swallowed RPC attempt must fail
        # the run even if an SDK catches the exception before opening a socket.
        rpc = stack.enter_context(
            patch.object(
                primary, "invoke", side_effect=AssertionError("Unexpected RPC")
            )
        )
        if primary.dispatcher.groups or view.list_event_handlers():
            raise AssertionError(
                "Expected an empty registry before installing the benchmark handlers"
            )
        services.sqlite["sudo_list"] = [PEER]
        add_permission_for_user(str(PEER), Permission("plugins.benchpyro"))
        telegram = Telegram()
        ids = count(1)
        seen = []
        add_noise = register_callbacks(primary, view, seen)
        dispatcher.install(primary)
        subscriptions = primary.dispatcher._pagermaid_subscriptions
        results = []
        previous = 0
        for size in args.sizes:
            add_noise(previous, size)
            modes, counts = plans(dispatcher, subscriptions, size)
            times = await measure(primary, telegram, modes, seen, ids, args)
            results.append((size, counts, times))
            previous = size
        rpc.assert_not_called()
        if blocked:
            raise AssertionError(f"Unexpected external operations: {blocked}")

    print(
        f"{platform.python_implementation()} {platform.python_version()} | "
        f"{platform.system()} {platform.release()} {platform.version()} {platform.machine()}"
    )
    print(f"Pyrogram {pyrogram.__version__} | Telethon {telethon.__version__}")
    print(
        f"SHA-256 prefixes: native extension {native_id}, dispatcher.py {dispatch_id}"
    )
    print(
        f"{args.warmup} warmup updates per mode/case, {args.repeat} alternating samples "
        f"of {args.iterations} updates. Medians in us/update"
    )
    print(
        "Decoded raw packet -> dispatch_packet -> SDK filters and callbacks. Sudo disabled for timing."
    )
    print(
        "Excludes setup, TL wire decode, queues, remote I/O and substantive plugin work."
    )
    print(
        "Linear supplies every slot in precomputed order. Ranges are min..max across batches."
    )
    for size, (selected, full), times in results:
        print(
            f"\n{size} unrelated owner commands split across SDKs with sudo companions. "
            f"Ordinary text selects {selected} indexed / {full} total slots"
        )
        print(
            f"{'Case':22} {'indexed us':>12} {'linear us':>12} {'linear/indexed':>15}  "
            "sample ranges in us (indexed | linear)"
        )
        for label, values in times.items():
            indexed, linear = values["indexed"], values["linear"]
            left, right = statistics.median(indexed), statistics.median(linear)
            ratio = right / left
            detail = " (no median gain)" if ratio <= 1 else ""
            print(
                f"{label:22} {left:12,.2f} {right:12,.2f} {ratio:14.2f}x  "
                f"{min(indexed):,.1f}..{max(indexed):,.1f} | "
                f"{min(linear):,.1f}..{max(linear):,.1f}{detail}"
            )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--sizes",
        type=int,
        nargs="+",
        default=[50, 500],
        help="increasing noise command counts",
    )
    parser.add_argument(
        "--warmup", type=int, default=5, help="untimed updates per case/mode"
    )
    parser.add_argument(
        "--iterations", type=int, default=20, help="updates per timed batch"
    )
    parser.add_argument("--repeat", type=int, default=5, help="paired samples per case")
    parser.add_argument("--instance", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if min(args.sizes) < 0 or args.sizes != sorted(set(args.sizes)):
        parser.error("--sizes must be strictly increasing nonnegative numbers")
    if min(args.warmup, args.iterations, args.repeat) < 1:
        parser.error("warmup, iterations and repeat must be positive")
    if args.instance:
        asyncio.run(instance(args))
    else:
        stage_and_run()
