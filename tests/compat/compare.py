"""Compare two standalone PagerMaid releases using fresh offline installations."""

import argparse
import difflib
import json
import os
import secrets
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from legacy_api import candidate_plan, compare_surface, declaration_plan

HERE = Path(__file__).resolve().parent


def stage(source, target):
    for name in ("pagermaid", "pyromod", "languages/built-in"):
        shutil.copytree(
            source / name,
            target / name,
            ignore=shutil.ignore_patterns("__pycache__", "*.pyc"),
        )
    shutil.copyfile(source / "config.gen.yml", target / "config.gen.yml")
    (target / "data").mkdir()
    shutil.copyfile(target / "config.gen.yml", target / "data/config.yml")
    (target / "data/alias.json").write_text(
        json.dumps({"compat_echo": "compat_alias"}), encoding="utf-8"
    )
    (target / "plugins").mkdir()
    shutil.copyfile(HERE / "sample_plugin.py", target / "plugins/compat_example.py")


def child_environment(directory):
    # In particular, never inherit STRING_SESSION, API keys, proxies or Sentry DSNs.
    system_keys = {
        "PATH",
        "PATHEXT",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "SYSTEMDRIVE",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
        "LANG",
        "LC_ALL",
    }
    env = {k: v for k, v in os.environ.items() if k.upper() in system_keys}
    local = str(directory)
    env.update(
        HOME=local,
        USERPROFILE=local,
        APPDATA=local,
        LOCALAPPDATA=local,
        TEMP=local,
        TMP=local,
        TMPDIR=local,
        API_ID="12345",
        API_HASH=secrets.token_hex(16),
        WEB_SECRET_KEY=secrets.token_hex(32),
        WEB_ENABLE="False",
        WEB_LOGIN="False",
        PGM_LANGUAGE="en",
        PGM_ALLOW_ANALYTIC="False",
        PGM_ERROR_REPORT="False",
        PGM_LOG="False",
        PGM_USE_PB="False",
        PGM_DEBUG="False",
        SENTRY_DSN="",
        SENTRY_DISABLE_UPDATE_CHECK="1",
    )
    return env


def snapshot(source, backend, python, plan=None):
    if not source.is_dir():
        raise ValueError(f"Deployment directory is missing: {source}")
    with tempfile.TemporaryDirectory(prefix=f"pagermaid-compat-{backend}-") as name:
        directory = Path(name)
        stage(source, directory)
        if plan is None:
            plan = {"mode": "reference", "modules": declaration_plan(source)}
        (directory / "comparison.json").write_text(json.dumps(plan), encoding="utf-8")
        run = subprocess.run(
            [python, "-I", "-B", "-X", "utf8", str(HERE / "probe.py"), backend],
            cwd=directory,
            env=child_environment(directory),
            check=False,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            timeout=120,
        )
        report = directory / "snapshot.json"
        if run.returncode or not report.exists():
            raise RuntimeError(
                f"{source} (exit {run.returncode})\n{run.stdout}{run.stderr}"
            )
        return json.loads(report.read_text(encoding="utf-8"))


def json_lines(value):
    return json.dumps(value, indent=2, ensure_ascii=False, sort_keys=True).splitlines()


def compare(reference, candidate):
    matches = compare_surface(reference["legacy_api"], candidate["legacy_api"])
    failed = False
    for role, result in (("reference", reference), ("candidate", candidate)):
        if "probe_failure" in result:
            print(f"{role} behavior probe failed:\n{result['probe_failure']}")
            failed = True
    if failed:
        return False
    for key in sorted((reference.keys() | candidate.keys()) - {"legacy_api"}):
        if key in reference and key in candidate and reference[key] == candidate[key]:
            continue
        matches = False
        lines = difflib.unified_diff(
            json_lines(reference.get(key)),
            json_lines(candidate.get(key)),
            fromfile=f"reference/{key}",
            tofile=f"candidate/{key}",
            lineterm="",
        )
        for line in lines:
            print(line)
    return matches


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", required=True, choices=("pyro", "modify"))
    parser.add_argument("--reference", required=True, type=Path)
    parser.add_argument(
        "--candidate", required=True, type=Path, help="Explicit legacy control tree; use unified/surface_check.py for the merged app"
    )
    parser.add_argument(
        "--python",
        default=sys.executable,
        help="Interpreter with this backend's dependencies",
    )
    args = parser.parse_args()
    candidate = args.candidate
    try:
        reference = snapshot(args.reference.resolve(), args.backend, args.python)
        plan = candidate_plan(reference["legacy_api"])
        actual = snapshot(candidate.resolve(), args.backend, args.python, plan)
        matches = compare(reference, actual)
        catalog = reference["legacy_api"]
        modules = sum(error is None for error in catalog["modules"].values())
        available = sum("unavailable" not in row for row in catalog["symbols"].values())
        print(
            f"{args.backend} legacy API: {modules}/{len(catalog['modules'])} reference modules importable, "
            f"{available}/{len(catalog['symbols'])} symbols resolved"
        )
        if "probe_failure" in reference or "probe_failure" in actual:
            return 2
        status = "MATCH" if matches else "DIFFER"
        builtins = sum(name.startswith("builtin/") for name in actual["listeners"])
        print(
            f"{args.backend}: {status} — {len(actual['modules'])} built-in modules, "
            f"{builtins} built-in registrations, {len(actual['native_handlers'])} SDK handlers, "
            f"{len(actual['web_operations'])} HTTP operations, "
            f"{len(actual['api'])} plugin API signatures, "
            f"{len(actual['dispatch'])} dispatch cases"
        )
        return 0 if matches else 1
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as exc:
        print(f"{args.backend}: probe failed: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
