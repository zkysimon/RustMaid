"""Check both pinned PagerMaid catalogs in one offline installation."""

import argparse
import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
from collections import Counter, defaultdict
from pathlib import Path
from zipfile import ZipFile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE.parent / "legacy_plugins"))

import check as legacy
import decorator_audit
from compare import child_environment

# These are the archive names used by the source-pinning audit.
ARCHIVES = {
    "pyro": (
        "pyro-cc82a684c63381abfa87738621e9515865f3c64a.zip",
        "legacy-asset-pyro-c1655b32a6220300bfe17e577b3c968853645ff0.zip",
    ),
    "modify": (
        "modify-75d9a59ef24e2b51baf121bcc8211e62ae567cd2.zip",
        "legacy-asset-modify-c3ac15017f70067d464bebe46ada87a44e088811.zip",
    ),
}
SAMPLES = {
    "pyro": (
        "get_status.py",
        "get_status/main.py",
        "2d9ce5a786e92c43e8ff2d1db664751297fb4291d23224b808aaab817f721c46",
    ),
    "modify": (
        "hyperlink.py",
        "old_plugins/hyperlink.py",
        "3af8ded48ab34701ffd050e23564ddd8fbfa9c78d21731a7244848400967160d",
    ),
}
COUNTS = {"pyro": (156, 186), "modify": (155, 335)}


def catalog(directory, dialect):
    expected = json.loads((HERE / "catalog" / f"{dialect}-v1.5.14.json").read_bytes())
    sdk = "pyrogram" if dialect == "pyro" else "telethon"
    roots = {"pagermaid", "pyromod", sdk, "httpx", "httpx2"}
    files, sites, rows = {}, defaultdict(list), []
    for index, archive in enumerate(ARCHIVES[dialect]):
        part, imports, _, decorators = legacy.inventory(
            directory / archive, dialect, bundled=bool(index)
        )
        files.update(part)
        rows.extend(decorators)
        for key, locations in imports.items():
            if key.partition(":")[0].split(".")[0] in roots:
                sites[key].extend(
                    loc for loc in locations if not part[loc[0]].endswith("maintenance")
                )
    targets = {key: locations for key, locations in sorted(sites.items()) if locations}
    if (
        targets.keys() != expected["exports"].keys()
        or len(targets) != COUNTS[dialect][0]
    ):
        raise ValueError(
            f"{dialect}: the pinned inventory and reference target sets differ"
        )
    return {
        "files": files,
        "imports": targets,
        "decorators": rows,
        "expected": expected,
    }


def reviewed_sample(directory, dialect):
    name, member, checksum = SAMPLES[dialect]
    with ZipFile(directory / ARCHIVES[dialect][0]) as archive:
        data = archive.read(legacy.PINS[dialect][0] + member)
    if hashlib.sha256(data).hexdigest() != checksum:
        raise ValueError(f"{dialect}/{member}: callback differs from reviewed source")
    return name, data


def stage(source, stage_dir):
    """Copy release code and templates only. Instance configuration and plugins stay out."""
    for name in ("pagermaid", "pagermaid_compat", "pyromod", "languages/built-in"):
        shutil.copytree(
            source / name,
            stage_dir / name,
            ignore=shutil.ignore_patterns("__pycache__", "*.pyc"),
        )
    for path in source.glob("_pagermaid_native*"):
        if path.is_file() and path.suffix in {".so", ".pyd"}:
            shutil.copyfile(path, stage_dir / path.name)
    (stage_dir / "data").mkdir()
    (stage_dir / "plugins").mkdir()
    shutil.copyfile(source / "config.gen.yml", stage_dir / "config.gen.yml")
    shutil.copyfile(source / "config.gen.yml", stage_dir / "data/config.yml")


def import_statement(key):
    module, _, name = key.partition(":")
    if not all(part.isidentifier() for part in module.split(".")) or (
        name and not name.isidentifier()
    ):
        raise ValueError(f"Expected an explicit, absolute import: {key!r}")
    if name:
        return f"from {module} import {name} as value\n"
    return f"import {module} as value\n"


def measure(root, request, original=None):
    args = ["--original", original] if original else []
    run = subprocess.run(
        [
            sys.executable,
            "-I",
            "-B",
            "-X",
            "utf8",
            str(HERE / "import_probe.py"),
            *args,
        ],
        check=False,
        input=json.dumps(request),
        encoding="utf-8",
        errors="replace",
        cwd=root,
        env=child_environment(root),
        capture_output=True,
        timeout=180,
    )
    if run.returncode:
        name = original or "merged"
        raise RuntimeError(
            f"{name} runtime probe failed ({run.returncode})\n{run.stdout}{run.stderr}"
        )
    return json.loads((root / "catalog-result.json").read_bytes())


def candidate_snapshot(source, directory, catalogs):
    with tempfile.TemporaryDirectory(prefix="pagermaid-unified-catalog-") as name:
        root = Path(name)
        stage(source, root)
        plugins = root / "plugins"
        plan, origins = {}, {}
        for dialect, data in catalogs.items():
            targets = {}
            for index, key in enumerate(data["imports"]):
                # Interleave discovery order. No archived expression is copied or evaluated.
                stem = f"catalog_{index:03}_{dialect}"
                (plugins / f"{stem}.py").write_text(
                    import_statement(key), encoding="utf-8"
                )
                # The installer records the source catalog for imports with no SDK hint.
                origins[stem] = dialect
                targets[key] = stem
            filename, sample = reviewed_sample(directory, dialect)
            (plugins / filename).write_bytes(sample)
            plan[dialect] = targets
        (root / "data/plugin_origins.json").write_text(
            json.dumps(origins), encoding="utf-8"
        )
        result = measure(root, plan)
        result["runtime"]["candidate"] = str(source)
        result["runtime"]["python_tree_sha256"] = tree_fingerprint(
            root, ("pagermaid", "pyromod", "pagermaid_compat")
        )
        return result


def tree_fingerprint(root, packages):
    digest = hashlib.sha256()
    for package in packages:
        for path in sorted((root / package).rglob("*.py"), key=Path.as_posix):
            digest.update(
                path.relative_to(root).as_posix().encode()
                + b"\0"
                + hashlib.sha256(path.read_bytes()).digest()
            )
    return digest.hexdigest()


def original_control(directory, dialect, source, data):
    """Optional remeasurement of the historical release using its existing offline probe."""
    expected = data["expected"]
    if (
        tree_fingerprint(source, ("pagermaid", "pyromod"))
        != expected["reference_tree_sha256"]
    ):
        raise ValueError(
            f"{dialect}: source differs from the recorded v1.5.14 reference"
        )
    with ZipFile(directory / ARCHIVES[dialect][0]) as archive:
        sample = archive.read(legacy.PINS[dialect][0] + "1A2B/main.py")
    samples = {"1A2B.py": sample}
    if dialect == "modify":
        name, contents = reviewed_sample(directory, dialect)
        samples[name] = contents
    with tempfile.TemporaryDirectory(prefix="pagermaid-legacy-") as temp:
        root = Path(temp)
        legacy.stage(source, root)
        (root / "plugins/compat_example.py").unlink()
        for name, body in samples.items():
            (root / "plugins" / name).write_bytes(body)
        result = measure(
            root,
            {
                "targets": sorted(data["imports"]),
                "decorator_origins": decorator_audit.framework_origins(
                    data["decorators"]
                ),
            },
            original=dialect,
        )
    if result["sdk_version"] != expected["sdk_version"]:
        raise ValueError(f"{dialect}: unexpected reference SDK {result['sdk_version']}")
    if result["decorator_api"]["signatures"] != expected["reference_signatures"]:
        raise ValueError(
            f"{dialect}: reference listener signatures differ from v1.5.14"
        )
    if result["decorator_api"]["aliases"] != expected["reference_methods"]:
        raise ValueError(f"{dialect}: reference listener aliases differ from v1.5.14")
    for key, shape in result["exports"].items():
        if (shape is None) != (key in expected["restored"]):
            raise ValueError(
                f"{dialect}/{key}: reference availability differs from v1.5.14"
            )
        if shape is not None and shape != reference_shape(expected["exports"][key]):
            raise ValueError(f"{dialect}/{key}: reference shape differs: {shape}")
    return {
        "commit": expected["upstream_commit"],
        "tree_sha256": result["python_tree_sha256"],
    }


def reference_shape(shape):
    """EnumMeta's name and constructor follow the running CPython minor version."""
    if shape.get("type") != "enum.EnumType":
        return shape
    from enum import Enum

    from probe import describe

    native_enum = describe(Enum("AuditEnum", ["member"]))
    return {**shape, "type": native_enum["type"], "signature": native_enum["signature"]}


def check_decorators(data, dialect, actual, gaps):
    expected = data["expected"]
    rows = []
    for row in data["decorators"]:
        previous = decorator_audit.method(row["origin"], expected["reference_methods"])
        if previous is None:
            continue
        result = {"status": "unavailable"}
        if actual["contract"]:
            result = decorator_audit.assess(row, actual["contract"])
            # This audit binds arguments. It does not measure option reads inside callbacks.
            result.pop("without_explicit_read", None)
        rows.append({**row, "reference_method": previous, "candidate": result})
        if result.get("method") != previous or result["status"] != "bound":
            gaps.append(
                f"{dialect}/{row['path']}:{row['line']} @{row['spelling']}: {result}"
            )
    if len(rows) != COUNTS[dialect][1]:
        gaps.append(
            f"{dialect}: only {len(rows)} baseline listener declarations classified"
        )
    return rows


def compare_results(catalogs, actual):
    gaps = list(actual["gaps"])
    report = {
        "runtime": actual["runtime"],
        "callbacks": actual["callbacks"],
        "catalogs": {},
        "gaps": gaps,
    }
    for dialect, data in catalogs.items():
        observed = actual["dialects"][dialect]
        expected = data["expected"]
        if observed["sdk_version"] != expected["sdk_version"]:
            gaps.append(
                f"{dialect}: expected SDK {expected['sdk_version']}, got {observed['sdk_version']}"
            )
        imports = {}
        for key, sites in data["imports"].items():
            before = reference_shape(expected["exports"][key])
            result = observed["imports"][key]
            exact = result["shape"] == before
            accepted = (
                result.get("native_identity", True)
                and result["dialect"] == dialect
                and (exact or result.get("comparable_shape") == before)
            )
            imports[key] = {
                "sites": sites,
                "restored": key in expected["restored"],
                "expected": before,
                **result,
                "exact_shape": exact,
                "matches": accepted,
            }
            if not accepted:
                path, line, _ = sites[0]
                gaps.append(
                    f"{dialect}/{path}:{line} {key}: expected {before}, observed {result}"
                )
        if (
            observed["contract"]
            and observed["contract"]["signatures"] != expected["reference_signatures"]
        ):
            gaps.append(
                f"{dialect}: listener or bound subcommand signature differs from v1.5.14"
            )
        rows = check_decorators(data, dialect, observed, gaps)
        report["catalogs"][dialect] = {
            "archives": dict(zip(("default", "asset"), ARCHIVES[dialect])),
            "framework_commit": expected["upstream_commit"],
            "sdk_version": observed["sdk_version"],
            "files_by_scope": Counter(data["files"].values()),
            "imports": imports,
            "expressions": len(data["decorators"]),
            "declarations": rows,
            "contract": {
                k: v
                for k, v in (observed["contract"] or {}).items()
                if k
                in {
                    "aliases",
                    "signatures",
                    "removed_keys",
                    "native_builder_parameters",
                }
            },
        }
        resolved = sum(entry["matches"] for entry in imports.values())
        bound = sum(row["candidate"]["status"] == "bound" for row in rows)
        exact = sum(entry["exact_shape"] for entry in imports.values())
        print(
            f"{dialect}: {resolved}/{len(imports)} compatible import shapes ({exact} exact), "
            f"{bound}/{len(rows)} decorator declarations"
        )
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--archives",
        type=Path,
        required=True,
        help="Directory containing the four pinned ZIPs",
    )
    parser.add_argument(
        "--candidate",
        type=Path,
        default=ROOT,
        help="Merged source or release directory",
    )
    parser.add_argument(
        "--report", type=Path, help="Write detailed evidence and gaps as JSON"
    )
    for dialect in ARCHIVES:
        parser.add_argument(
            f"--reference-{dialect}",
            type=Path,
            help="Optionally verify the stored original shapes",
        )
    args = parser.parse_args()
    catalogs = {dialect: catalog(args.archives, dialect) for dialect in ARCHIVES}
    controls = {}
    for dialect, data in catalogs.items():
        source = getattr(args, "reference_" + dialect)
        if source:
            controls[dialect] = original_control(args.archives, dialect, source, data)
    actual = candidate_snapshot(args.candidate.resolve(), args.archives, catalogs)
    report = compare_results(catalogs, actual)
    if controls:
        report["original_controls"] = controls
    if args.report:
        args.report.write_text(
            json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
        )
    for gap in report["gaps"]:
        print("GAP", gap)
    if not report["gaps"]:
        print(
            "Both catalog dialects and reviewed callbacks passed in one offline application."
        )
    return int(bool(report["gaps"]))


if __name__ == "__main__":
    raise SystemExit(main())
