"""Benchmark candidate selection offline: python -m tools.benchmark_router

Times only lookups. Each implementation receives the same prebuilt registry
and event sequence. No SDK objects or handler callbacks are involved.
"""

import argparse
import re
import statistics
import timeit
from collections import defaultdict
from functools import partial

from _pagermaid_native import Router

SIMPLE = re.compile(r"[a-zA-Z0-9_-]+(?: [a-zA-Z0-9_-]+)*")
FIRST_WORD = re.compile(
    r"^[\s\S](?:(?:pyro|modify):)?([a-z0-9_-]+)(?= |$)", re.IGNORECASE
)
FOLD = str.maketrans("İıſK", "iisk")


def fixture(count):
    rows = [
        (0, 30, "pyro", "new", "plugin", ",，/"),
        (1, 30, "modify", "new", "plugin", "-/"),
        (2, 0, "modify", "*", "plugin list", "-/"),
        (3, 19, "pyro", "edit", "plugin list", ",，/"),
        (4, 72, "pyro", "new", "", ""),
        (5, 50, "modify", "*", "", ""),
        (6, 49, "pyro", "edit", "ski", ",，/"),
        (7, 50, "pyro", "new", "x|alternate", ",，/"),
    ]
    for i in range(count):
        sdk, prefixes = ("pyro", ",，/") if i % 2 else ("modify", "-/")
        kind = ("new", "edit", "*")[i % 3]
        rows.append((8 + i, i % 101, sdk, kind, f"command_{i:04}", prefixes))
    events = (
        ("new", "ordinary conversation"),
        ("new", "/plugin list"),
        ("edit", "，PLUGIN LIST\n"),
        ("new", "/PyRo:plugin"),
        ("new", "/modİfy:plugin list extra"),
        ("edit", ",ſKı"),
        ("edit", "/unknown argument"),
        ("callback_query", ""),
        ("edit", "/plugin\nnot a delimiter"),
        ("new", "/command_0000"),
        ("new", "＋plugin"),
        ("new", "/plugin " + "a long captured argument " * 200),
    )
    return rows, events


def python_registries(rows):
    # Both Python baselines compile the same regexes once and preselect event
    # kinds. The second also indexes the first command word before testing the
    # full pattern, so the comparison exposes the effect of indexing itself.
    compiled = []
    for rank, (slot, _, sdk, kind, command, prefixes) in enumerate(
        sorted(rows, key=lambda row: row[1])
    ):
        word = None
        pattern = None
        if SIMPLE.fullmatch(command):
            word = command.partition(" ")[0].lower()
            alternatives = [
                rf"/(?:{sdk}:)?" if ch == "/" else re.escape(ch) for ch in prefixes
            ]
            # A candidate lookup only needs the boundary. Consuming the always
            # matching argument capture would charge Python for scanning work
            # outside this benchmark's scope.
            pattern = re.compile(
                rf"^(?:{'|'.join(alternatives)}){command}(?: |$)", re.IGNORECASE
            )
        compiled.append((kind, word, rank, slot, pattern))
    groups = {}
    for kind in {row[0] for row in compiled} | {"*"}:
        scan_rows = []
        generic = []
        words = defaultdict(list)
        for event, word, rank, slot, pattern in compiled:
            if event not in ("*", kind):
                continue
            scan_rows.append((slot, pattern))
            if word is None:
                generic.append((rank, slot))
            else:
                words[word].append((rank, slot, pattern))
        groups[kind] = scan_rows, generic, tuple(slot for _, slot in generic), words

    def scan(kind, text):
        rows = groups.get(kind, groups["*"])[0]
        return tuple(
            slot for slot, pattern in rows if pattern is None or pattern.match(text)
        )

    def indexed(kind, text):
        _, generic, generic_slots, words = groups.get(kind, groups["*"])
        match = FIRST_WORD.match(text)
        if not match:
            return generic_slots
        candidates = words.get(match[1].translate(FOLD).lower())
        if not candidates:
            return generic_slots
        found = [
            (rank, slot) for rank, slot, pattern in candidates if pattern.match(text)
        ]
        if not found:
            return generic_slots
        return tuple(slot for _, slot in sorted(generic + found))

    return scan, indexed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--commands", type=int, default=800, help="unrelated command registrations"
    )
    parser.add_argument(
        "--iterations",
        type=int,
        default=300,
        help="complete event sequences per sample",
    )
    parser.add_argument(
        "--repeat", type=int, default=5, help="samples per implementation"
    )
    args = parser.parse_args()
    if args.commands < 0 or min(args.iterations, args.repeat) < 1:
        parser.error(
            "commands must be nonnegative and iterations and repeat must be positive"
        )

    rows, events = fixture(args.commands)
    scan, indexed = python_registries(rows)
    native = Router(rows).match
    for event in events:
        expected = scan(*event)
        if expected != indexed(*event) or expected != native(*event):
            raise AssertionError(f"candidate mismatch for {event!r}")

    def batch(match):
        for kind, text in events:
            match(kind, text)

    print(
        f"{len(rows)} registrations, {len(events)} event cases, {args.repeat} samples"
    )
    timings = []
    for label, match in (
        ("Python regex scan", scan),
        ("Python word index", indexed),
        ("C++ Router", native),
    ):
        samples = timeit.repeat(
            partial(batch, match), number=args.iterations, repeat=args.repeat
        )
        ns = statistics.median(samples) * 1e9 / (args.iterations * len(events))
        timings.append(ns)
        print(f"{label:20s} {ns:10,.0f} ns/lookup")
    print(
        f"Scan/native {timings[0] / timings[2]:.2f}x, indexed Python/native {timings[1] / timings[2]:.2f}x"
    )


if __name__ == "__main__":
    main()
