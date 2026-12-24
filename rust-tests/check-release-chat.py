#!/usr/bin/env python3
"""Measure packaged RustMaid chat help and selected read-only edits offline (Python 3.10+ and PyYAML)."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

import yaml


# Literal @listener(command=...) names from pagermaid/modules at these revisions.
PYRO_SHA = "35fff9bd735c0bc07f524133e19029cea6821058"
MODIFY_SHA = "96b7e623bb036e7f193debd30c85d6c8b2a8aaf0"
PYRO = set("""
    alias apt apt_source backup block del deny eval ghost help help_raw id lang log
    ping pingdc profile prune re recovery reload restart selfprune send_log sh stats
    status sudo sysinfo time unblock update uslog yourprune
""".split())
MODIFY = PYRO | {"bio", "connection", "name", "pfp", "rmpfp", "username"}
MOVED = {"apt_source": "source"}
ROOTS = (MODIFY - MOVED.keys()) | {"prefix"}

NO_ARGUMENTS = "status ping id sysinfo stats connection pingdc backup recovery restart send_log pfp del prune".split()

# Translator-owned labels come from the checked-in catalogue. Argument *kinds*
# and literal machine tokens are independently checked here and by real commands.
ARG_KEYS = {name: f"{name}_parameters" for name in
            ("reload", "time", "re", "selfprune", "yourprune", "log", "username", "bio",
             "name", "lang", "help", "sh", "eval", "prefix", "alias")}
ARG_KEYS.update(help_raw="help_parameters", uslog="log_parameters",
                **dict.fromkeys(("profile", "block", "unblock"), "user_target_parameters"))
OPTIONAL = "reload time re selfprune log uslog username bio lang help help_raw profile block unblock".split()
LABEL_KEYS = """use_method need_permission status_hint status_uptime status_uptime_under_day
    time_time arg_error id_chat id_sender id_message id_topic status_platform apt_name apt_plugin_list
    apt_no_running_plugins apt_no_disabled_plugins apt_no_load_failed_plugins lang_current_lang
    lang_all_lang pfp_des del_des prune_des""".split()
LOCALES = ("en", "ja", "zh-cn", "zh-tw")
CLOCK = {",time": "+0800", ",time -7": "-0700", ",time +8": "+0800",
         ",time Asia/Kathmandu": "+0545", ",time CN": "+0800"}
SAMPLES = (",status", ",status health", *CLOCK, ",time Not/A/Zone", ",id", ",sysinfo",
           ",apt", ",apt status", ",lang", ",prefix", ",ping")
CHAT, SENDER, TOPIC = -1000000000901, 101, 17


def check(condition, message):
    if not condition:
        raise SystemExit(message)


def validate_catalog(code, data):
    check(isinstance(data, dict), f"{code}: expected a catalogue mapping")
    for key in sorted({*ARG_KEYS.values(), *LABEL_KEYS}):
        value = data.get(key)
        check(isinstance(value, str) and value.strip(), f"{code}: missing/empty {key}")
    for name in (*OPTIONAL, "yourprune"):
        value = data[ARG_KEYS[name]]
        pattern = r"<[^<>\n]+>" if name == "yourprune" else r"\[[^\[\]\n]+\]"
        check(re.fullmatch(pattern, value) and value[1:-1].strip(),
              f"{code}: {name} argument must be {'required' if name == 'yourprune' else 'optional'}")


def catalogs():
    root = Path(__file__).resolve().parents[1] / "languages/built-in"
    result = {}
    for code in LOCALES:
        data = yaml.safe_load((root / f"{code}.yml").read_text(encoding="utf-8"))
        validate_catalog(code, data)
        result[code] = data
    return result


def registrations(report):
    check(report["plugins"] == [] and report["load_errors"] == [], "Expected an empty instance")
    rows = report["registrations"]
    top_level = [r for r in rows if r.get("command") and r.get("parent") is None]
    roots = {r["command"]: r for r in top_level}
    check(len(roots) == len(top_level), "A built-in root is registered more than once")
    check(all(row.get("builtin") is True for row in roots.values()), "Expected only built-in roots")
    check(roots.keys() == ROOTS,
          f"Root commands: missing {sorted(ROOTS - roots.keys())}, extra {sorted(roots.keys() - ROOTS)}")
    children = {r["command"] for r in rows if r.get("parent") == "apt"}
    check(set(MOVED.values()) <= children and "reload" not in children, "Expected apt source, not apt reload")
    return roots


def replay(run, commands):
    events = [
        {"id": i, "chat_id": CHAT, "sender_id": SENDER, "topic_id": TOPIC, "outgoing": True,
         "kind": "message", "text": cmd, "raw": {"rich_editable": False}}
        for i, cmd in enumerate(commands, 11)
    ]
    steps = []
    intermediate = set()
    for event in events:
        edit = {"op": "edit", "chat_id": CHAT, "message_id": event["id"]}
        if event["text"] == ",ping":
            intermediate.add(len(steps) + 1)
            steps.extend([
                {"expect": {"op": "raw", "chat_id": CHAT, "extra": {"tl": "7He+egAAAAAAAAAA"}},
                 "value": {"tl": "xXN3NBAAAAAAAAAAAAAAAAAAAAA="}},
                {"expect": {**edit, "extra": {"topic_id": TOPIC}}},
            ])
        steps.append({"expect": edit})
    with tempfile.TemporaryDirectory() as tmp:
        fixture = Path(tmp) / "responses.ndjson"
        fixture.write_text("".join(json.dumps(s) + "\n" for s in steps), encoding="utf-8")
        output = run("replay", "-", "--responses", str(fixture),
                     stdin="".join(json.dumps(event) + "\n" for event in events))
    records = output.splitlines()
    check(len(records) == len(steps), "Incorrect number of outbound actions")
    # The checked transcript already verifies the typed ping and first edit.
    for i in intermediate:
        action = json.loads(records[i])["action"]
        check(action["text"].strip() and action["extra"]["topic_id"] == TOPIC, ",ping: missing progress edit")
    lines = [line for i, (step, line) in enumerate(zip(steps, records, strict=True))
             if step["expect"]["op"] == "edit" and i not in intermediate]
    edits = {}
    for event, line in zip(events, lines, strict=True):
        cmd = event["text"]
        record = json.loads(line)
        action = record["action"]
        check(record["type"] == "action" and action["op"] == "edit" and action["chat_id"] == CHAT
              and action["message_id"] == event["id"] and action["extra"]["topic_id"] == TOPIC
              and action["extra"].get("native_rich", False) is False,
              f"{cmd}: expected an ordinary edit in the same topic")
        edits[cmd] = action
    return edits


def spans(cmd, action, fragments, *, exact=True):
    """Locate the visible fragments in order, then compare their actual Telegram entity ranges."""
    text = action["text"]
    expected = []
    cursor = 0
    for style, fragment in fragments:
        start = text.find(fragment, cursor)
        check(fragment and start >= 0, f"{cmd}: missing visible {style} fragment")
        expected.append({"type": style, "offset": len(text[:start].encode("utf-16-le")) // 2,
                         "length": len(fragment.encode("utf-16-le")) // 2})
        cursor = start + len(fragment)
    actual = action["extra"].get("entities", [])
    matches = actual == expected if exact else all(entity in actual for entity in expected)
    check(matches, f"{cmd}: incorrect UTF-16 entity ranges or styles")


def measure_help(name, row, action, tr):
    cmd = f",help {name}"
    lines = action["text"].split("\n", 2)
    label, required = tr["use_method"] + ":", tr["need_permission"] + ":"
    usage = lines[0].removeprefix(label + " ")
    permission = row.get("permission") or ("system." if row.get("need_admin") else "modules.") + name
    check(usage != lines[0] and len(lines) >= 2 and lines[1] == f"{required} {permission}",
          f"{cmd}: missing visible usage or incorrect permission")
    spelling, _, args = usage.partition(" ")
    check(spelling == f",{name}" and usage == usage.strip(), f"{cmd}: wrong command in {usage!r}")
    if name in NO_ARGUMENTS:
        check(not args, f"{cmd}: unexpected arguments {args!r}")
    elif name in ARG_KEYS:
        check(args == tr[ARG_KEYS[name]], f"{cmd}: usage differs from {ARG_KEYS[name]}")
    elif name == "update":
        check(args == "[true|debug]", f"{cmd}: missing supported update options")
    if name in ("pfp", "del", "prune"):
        check(len(lines) == 3 and lines[2] == tr[f"{name}_des"], f"{cmd}: missing reply instruction in description")
    if name == "apt":
        options = re.fullmatch(r"\[([a-z]+(?:\|[a-z]+)*)\]", args)
        check(options and {"install", "update", "remove", "source", "status"} <= set(options[1].split("|")) and "reload" not in options[1].split("|"),
              f"{cmd}: expected optional subcommands without a global required name, got {usage!r}")
    extra = action["extra"]
    check(extra.get("no_webpage") is True, f"{cmd}: link preview enabled")
    spans(cmd, action, [("bold", label), ("code", usage), ("bold", required), ("code", permission)])
    return {
        "usage": usage, "permission": permission, "entities": extra["entities"],
        "no_webpage": extra["no_webpage"], "op": action["op"], "chat_id": action["chat_id"],
        "message_id": action["message_id"], "topic_id": extra["topic_id"],
    }


def check_samples(edits, help_pages, tr):
    overviews = []
    for cmd in (",status", ",status health"):
        status = edits[cmd]
        check(f"{tr['status_uptime']}: {tr['status_uptime_under_day']}" in status["text"].splitlines(), f"{cmd}: incorrect first-day uptime")
        spans(cmd, status, [("bold", tr["status_hint"]), ("code", tr["status_uptime_under_day"])], exact=False)
        # CPU, RAM and swap samples can change between the two messages.
        overviews.append(re.sub(r"\d+(?:\.\d+)?%|—", "<sample>", status["text"]))
    check(overviews[0] == overviews[1], ",status health: differs from the regular status overview")

    for cmd, offset in CLOCK.items():
        heading, _, stamp = edits[cmd]["text"].partition("\n")
        check(tr["time_time"] in heading and re.fullmatch(
            r"📅 \d{4}-\d{2}-\d{2} \d{2}:\d{2} " + re.escape(offset), stamp),
            f"{cmd}: wrong time format or UTC offset: {stamp!r}")
        spans(cmd, edits[cmd], [("bold", heading), ("code", stamp)])
    check(edits[",time Not/A/Zone"]["text"] == tr["arg_error"], "invalid zone was not rejected")
    ids = [("id_chat", CHAT), ("id_sender", SENDER), ("id_message", edits[",id"]["message_id"]), ("id_topic", TOPIC)]
    info = edits[",sysinfo"]["text"]
    for key in ("status_platform", "status_uptime"):
        check(any(line.startswith(tr[key] + ": ") and line[len(tr[key]) + 2:].strip()
                  for line in info.splitlines()), f",sysinfo: missing {key}")
    check(",prefix set" in edits[",prefix"]["text"], ",prefix: missing prefix usage")
    check(re.search(r"\bPING: \d+(?:\.\d+)? ms \| MSG: \d+(?:\.\d+)? ms$", edits[",ping"]["text"]),
          ",ping: expected measured RPC and message latency")
    by_command = {
        ",id": [part for label, value in ids for part in [("bold", tr[label]), ("code", str(value))]],
        ",sysinfo": [("code", info)],
        ",apt": [("bold", tr["apt_name"]), ("code", help_pages["apt"]["usage"])],
        ",apt status": [("bold", tr["apt_plugin_list"]), ("code", tr["apt_no_running_plugins"]), ("code", tr["apt_no_disabled_plugins"]),
                        ("code", tr["apt_no_load_failed_plugins"])],
        ",lang": [("bold", tr["lang_current_lang"]), ("code", "zh-cn"), ("bold", tr["lang_all_lang"]),
                  *(("code", lang) for lang in ("en", "ja", "zh-cn", "zh-tw"))],
        ",prefix": [], ",ping": [],
    }
    for cmd, fragments in by_command.items():
        spans(cmd, edits[cmd], fragments)


def measure(program, tr):
    # Exercise a supplementary character in an actual UTF-16 span from the clock.
    account_env = {"API_ID", "API_HASH", "BOT_TOKEN", "PHONE_NUMBER", "STRING_SESSION",
                   "WEB_LOGIN", "QRCODE_LOGIN", "WEB_SECRET_KEY"}
    env = {k: v for k, v in os.environ.items()
           if k not in account_env and not k.startswith(("PGM_", "PAGERMAID_", "RUSTMAID_", "TELEGRAM_"))}
    env.update(PGM_LANGUAGE="zh-cn", PGM_DATE_FORM="📅 %Y-%m-%d", PGM_TIME_FORM="%H:%M %z", PGM_REGION="CN", WEB_ENABLE="false")
    with tempfile.TemporaryDirectory(prefix="rustmaid-chat-") as root:
        def run(*args, stdin=""):
            return subprocess.run([program, "--root", root, *args], cwd=root, env=env, input=stdin,
                                  encoding="utf-8", stdout=subprocess.PIPE, check=True, timeout=90).stdout

        run("init")
        roots = registrations(json.loads(run("apt", "status", "--json")))
        names = sorted(roots)
        edits = replay(run, [*(f",help {name}" for name in names), *SAMPLES])
        help_pages = {name: measure_help(name, roots[name], edits[f",help {name}"], tr) for name in names}
        check_samples(edits, help_pages, tr)

    # Only help metadata and the names of successful probes leave the temporary instance.
    return {
        "language": "zh-cn",
        "upstream": {
            "Pyro": {"sha": PYRO_SHA, "commands": sorted(PYRO)},
            "Modify": {"sha": MODIFY_SHA, "commands": sorted(MODIFY)},
        },
        "moved_commands": {old: f"apt {child}" for old, child in MOVED.items()},
        "registered_roots": names,
        "help": help_pages,
        "read_only_replay": list(SAMPLES),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("program", type=Path, help="path to the extracted unified archive's bin/rustmaid[.exe]")
    parser.add_argument("--report", type=Path, help="write the successful measurement as UTF-8 JSON")
    args = parser.parse_args()
    program = args.program.resolve(strict=True)
    if args.report:
        check(args.report.resolve() != program, "The report path points to the executable")
    report = measure(program, catalogs()["zh-cn"])
    if args.report:
        digest = hashlib.sha256()
        with program.open("rb") as executable:
            for chunk in iter(lambda: executable.read(1024 * 1024), b""):
                digest.update(chunk)
        report["program_sha256"] = digest.hexdigest()
        info = program.parent.parent / "RELEASE-INFO.json"
        if info.is_file():
            release = json.loads(info.read_bytes())
            report["release"] = {key: release[key] for key in ("commit", "version", "target", "flavor")}
        data = json.dumps(report, ensure_ascii=False, indent=2) + "\n"
        staged = tempfile.NamedTemporaryFile(dir=args.report.parent, delete=False)
        try:
            with staged:
                staged.write(data.encode("utf-8"))
            os.replace(staged.name, args.report)
        finally:
            Path(staged.name).unlink(missing_ok=True)
    print(f"Packaged zh-cn chat replay passed: {len(report['help'])} registered root help pages, "
          f"{len(SAMPLES)} read-only command cases.")


if __name__ == "__main__":
    main()
