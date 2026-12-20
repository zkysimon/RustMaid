"""Compare both pinned v1.5.14 Python APIs with one running PagerMaid application."""

import argparse
import gzip
import json
import platform
import subprocess
import sys
import tempfile
from importlib import metadata
from pathlib import Path

from catalog_check import stage, tree_fingerprint
from compare import child_environment, snapshot
from legacy_api import candidate_plan, declaration_plan
from surface_shapes import shape_changes

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
FROZEN_BASELINE = HERE / "surface_v1514.json.gz"
DIALECTS = ("pyro", "modify")
SDK_ROOTS = {
    "pyro": {
        "pyrogram": ["Client"],
        "pagermaid.services": ["bot"],
        "pyrogram.types": ["Message", "User", "Chat"],
    },
    "modify": {
        "telethon": ["TelegramClient"],
        "pagermaid.services": ["bot"],
        "telethon.tl.patched": ["Message"],
        "telethon.events": ["NewMessage.Event", "MessageEdited.Event"],
    },
}
PLUGIN = """import {sdk}
from importlib import import_module
from pagermaid.services import bot, sqlite, scheduler
from pagermaid.static import read_context
from pagermaid.enums.command import CommandHandler

def resolve(name):
    module = import_module(name)
    if __import__(name, globals(), locals(), ("__name__",), 0) is not module:
        raise ImportError(f"Inconsistent scoped import for {{name}}")
    return module
"""
ADDITIVE = {"compatible signature change", "additional accessor"}


def provenance(dialect):
    path = HERE / "catalog" / f"{dialect}-v1.5.14.json"
    return json.loads(path.read_bytes())


def read_reference(root, dialect):
    pinned = provenance(dialect)
    if (
        tree_fingerprint(root, ("pagermaid", "pyromod"))
        != pinned["reference_tree_sha256"]
    ):
        raise ValueError(f"{root} is not the pinned {dialect} Python source tree")
    plan = {
        "mode": "reference",
        "modules": declaration_plan(root),
        "detailed": True,
        "sdk_roots": SDK_ROOTS[dialect],
    }
    data = snapshot(root, dialect, sys.executable, plan)
    if failure := data.get("probe_failure"):
        raise RuntimeError(f"{dialect} reference behavior probe failed:\n{failure}")
    return {
        "declared": data["legacy_api"],
        "sdk": data["sdk_surface"],
        "commit": pinned["upstream_commit"],
        "python": platform.python_version(),
        "platform": sys.platform,
        "sdk_version": metadata.version(
            "pyrogram" if dialect == "pyro" else "telethon"
        ),
    }


def candidate(source, references):
    plans = {
        d: {
            group: {**candidate_plan(references[d][group]), "detailed": True}
            for group in ("declared", "sdk")
        }
        for d in DIALECTS
    }
    with tempfile.TemporaryDirectory(prefix="pagermaid-surface-") as scratch:
        root = Path(scratch)
        stage(source, root)
        for dialect, sdk in (("pyro", "pyrogram"), ("modify", "telethon")):
            (root / "plugins" / f"surface_{dialect}.py").write_text(
                PLUGIN.format(sdk=sdk), encoding="utf-8"
            )
        run = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", str(HERE / "surface_probe.py")],
            cwd=root,
            env=child_environment(root),
            input=json.dumps(plans),
            encoding="utf-8",
            errors="replace",
            capture_output=True,
            check=False,
            timeout=180,
        )
        if run.returncode:
            raise RuntimeError(
                f"Unified worker exited {run.returncode}:\n{run.stdout}{run.stderr}"
            )
        result = json.loads((root / "surface-result.json").read_bytes())
        result["runtime"].update(
            source=str(source),
            python=platform.python_version(),
            platform=sys.platform,
            python_tree_sha256=tree_fingerprint(
                root, ("pagermaid", "pyromod", "pagermaid_compat")
            ),
        )
        result["reference"] = {
            d: {k: v for k, v in references[d].items() if k not in ("declared", "sdk")}
            for d in DIALECTS
        }
        return result


def audience(path):
    mod, _, member = path.partition(":")
    if mod in {"pagermaid.modules.sentry", "pagermaid.modules.mixpanel"}:
        return "telemetry implementation"
    if any(part.startswith("_") for part in mod.split(".")) or mod.startswith(
        "pagermaid.update.v"
    ):
        return "implementation module"
    if member.split(".")[-1].startswith("old") and mod.split(".")[0] in {
        "pyrogram",
        "telethon",
        "pagermaid",
    }:
        return "SDK patch backup"
    return "plugin-visible"


def report_changes(references, result):
    differences = []
    blocking = 0
    result["summary"] = {}
    for dialect in DIALECTS:
        result["summary"][dialect] = {}
        observed = result["observed"][dialect]
        for group in ("declared", "sdk"):
            ref = references[dialect][group]
            actual = observed[group]
            local = []
            exact = additive = 0
            for name, old_error in ref["modules"].items():
                if (
                    old_error
                    or actual["modules"].get(name)
                    or name not in actual["modules"]
                ):
                    local.append(
                        (
                            name,
                            [
                                (
                                    "module unavailable",
                                    str(old_error or actual["modules"].get(name)),
                                )
                            ],
                            old_error,
                            actual["modules"].get(name),
                        )
                    )
            for path, old in sorted(ref["symbols"].items()):
                new = actual["symbols"].get(path, {"unavailable": "missing lookup"})
                reasons = shape_changes(old, new)
                if not reasons:
                    exact += 1
                elif all(kind in ADDITIVE for kind, _ in reasons):
                    additive += 1
                if group == "sdk" and path in result["consolidation"][dialect]:
                    reasons.append(
                        (
                            "primary-owned operation",
                            result["consolidation"][dialect][path],
                        )
                    )
                if reasons:
                    local.append((path, reasons, old, new))
            accessible = sum(
                "unavailable" not in row for row in actual["symbols"].values()
            )
            modules = sum(error is None for error in actual["modules"].values())
            total = len(ref["symbols"])
            result["summary"][dialect][group] = {
                "reference_symbols": total,
                "resolved": accessible,
                "exact_shapes": exact,
                "additive_only_shapes": additive,
                "other_shape_differences": total - exact - additive,
            }
            print(
                f"{dialect} {group}: {modules}/{len(ref['modules'])} modules, {accessible}/{total} symbols resolved, "
                f"{exact} exact shapes, {additive} additive only, {total - exact - additive} other shape differences"
            )
            for path, reasons, before, after in local:
                scope = audience(path)
                if (
                    dialect == "modify"
                    and path.removeprefix("pagermaid.services:bot.")
                    in result["primary_owned"]
                ):
                    scope = "authentication owned by primary"
                elif dialect == "modify" and path in {
                    "pagermaid.services:bot.start",
                    "pagermaid.services:bot.disconnect",
                    "pagermaid.services:bot.set_proxy",
                }:
                    scope = "transport lifecycle on primary"
                changed = any(kind not in ADDITIVE for kind, _ in reasons)
                blocking += int(changed)
                differences.append(
                    {
                        "dialect": dialect,
                        "group": group,
                        "path": path,
                        "scope": scope,
                        "blocking": changed,
                        "reasons": reasons,
                        "reference": before,
                        "candidate": after,
                    }
                )
                for kind, detail in reasons:
                    print(f"  [{scope}] {path} -- {kind}: {detail}")
        for path, action in result["consolidation"][dialect].items():
            if path.startswith("pagermaid.modules.mixpanel:"):
                print(f"  [intentionally inactive telemetry] {path} -- {action}")
        origins = result["origins"][dialect]
        renamed = {name: origin for name, origin in origins.items() if name != origin}
        exact_names = len(origins) - len(renamed)
        result["summary"][dialect]["module_names"] = {
            "exact": exact_names,
            "renamed": renamed,
        }
        print(
            f"{dialect}: {exact_names} exact public module names, {len(renamed)} renamed implementations"
        )
        for label, test in result["role_checks"][dialect].items():
            if test["passed"]:
                print(f"  role passed: {label}")
            else:
                print(f"  role FAILED: {label}: {test}")

    print(
        f"One primary client in PID {result['runtime']['pid']}. "
        f"{len(differences)} differing rows, {blocking} beyond additive signatures."
    )
    return differences, blocking


def validate_baseline(references):
    for dialect, expected in (("pyro", (88, 525)), ("modify", (83, 427))):
        ref = references[dialect]
        if ref["commit"] != provenance(dialect)["upstream_commit"]:
            raise ValueError(f"Wrong {dialect} baseline revision")
        if (
            len(ref["declared"]["modules"]),
            len(ref["declared"]["symbols"]),
        ) != expected:
            raise ValueError(
                f"Incomplete {dialect} declared reference inventory; expected {expected}"
            )
        for name in ref["declared"]["modules"]:
            parts = name.split(".")
            if (
                parts[0] not in {"pagermaid", "pyromod"}
                or "__main__" in parts
                or not all(part.isidentifier() for part in parts)
            ):
                raise ValueError(f"Unexpected module in {dialect} baseline: {name}")
        if ref["sdk"]["modules"].keys() != SDK_ROOTS[dialect].keys():
            raise ValueError(f"Unexpected direct SDK module set in {dialect} baseline")
        for mod, names in SDK_ROOTS[dialect].items():
            if mod not in ref["sdk"]["modules"] or not all(
                any(key.startswith(f"{mod}:{name}.") for key in ref["sdk"]["symbols"])
                for name in names
            ):
                raise ValueError(f"Missing direct SDK baseline for {dialect} {mod}")
        for name in (
            "pagermaid.services:bot.send_message",
            "pagermaid.services:bot.get_me",
        ):
            if "parameters" not in ref["sdk"]["symbols"][name]["signature"]:
                raise ValueError(
                    f"Incomplete native API baseline for {dialect}: {name}"
                )


def write_json(path, data):
    path.write_text(
        json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )


def read_baseline(path):
    payload = path.read_bytes()
    if path.suffix == ".gz":
        payload = gzip.decompress(payload)
    return json.loads(payload)


def write_baseline(path, data):
    if path.suffix != ".gz":
        write_json(path, data)
        return
    payload = json.dumps(
        data, ensure_ascii=False, sort_keys=True, separators=(",", ":")
    ).encode()
    path.write_bytes(gzip.compress(payload, mtime=0))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path, default=ROOT)
    parser.add_argument(
        "--baseline", type=Path, help="Read previously measured pinned reference data"
    )
    parser.add_argument(
        "--write-baseline", type=Path, help="Save measured reference data"
    )
    parser.add_argument(
        "--report", type=Path, help="Save the resolved scopes and differences"
    )
    for dialect in DIALECTS:
        parser.add_argument(
            f"--{dialect}-reference",
            type=Path,
            help=f"Remeasure the pinned {dialect} checkout with this interpreter",
        )
    args = parser.parse_args()
    source_paths = {d: getattr(args, f"{d}_reference") for d in DIALECTS}
    if args.baseline and any(source_paths.values()):
        parser.error("Choose a measured baseline or reference checkouts")
    if any(source_paths.values()) or (args.write_baseline and not args.baseline):
        default_root = Path(tempfile.gettempdir()) / "opencode"
        references = {
            d: read_reference(
                source_paths[d]
                or default_root / f"pagermaid-reference-{d.title()}-b062",
                d,
            )
            for d in DIALECTS
        }
    else:
        references = read_baseline(args.baseline or FROZEN_BASELINE)
    validate_baseline(references)
    if args.write_baseline:
        write_baseline(args.write_baseline, references)
    for dialect, ref in references.items():
        here = (
            platform.python_version(),
            sys.platform,
            metadata.version("pyrogram" if dialect == "pyro" else "telethon"),
        )
        measured = (ref["python"], ref["platform"], ref["sdk_version"])
        if measured != here:
            print(
                f"{dialect} baseline environment {measured}, current environment {here}. "
                "The comparison includes environment-dependent defaults."
            )
    result = candidate(args.candidate.resolve(), references)
    differences, blocking = report_changes(references, result)
    if args.report:
        write_json(
            args.report, {**result, "differences": differences, "blocking": blocking}
        )
    failed_roles = any(
        not test["passed"]
        for checks in result["role_checks"].values()
        for test in checks.values()
    )
    return int(bool(blocking or failed_roles))


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (
        KeyError,
        OSError,
        ValueError,
        RuntimeError,
        subprocess.TimeoutExpired,
    ) as exc:
        print(f"Surface probe failed: {exc}", file=sys.stderr)
        raise SystemExit(2) from None
