"""Compare published extension imports and static decorator call shapes on two standalone releases."""

import argparse
import ast
import hashlib
import json
import subprocess
import sys
import tempfile
import warnings
from collections import defaultdict
from pathlib import Path
from zipfile import ZipFile

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent / "compat")]
import decorator_audit
from compare import child_environment, stage

# Codeload ZIP prefix, deployed list.json digest, and fingerprint of every Python file.
PINS = {
    "pyro": (
        "PagerMaid_Plugins_Pyro-cc82a684c63381abfa87738621e9515865f3c64a/",
        "09a1dabcee166a39b11fdbf2592a40c41aa5f80681840f1544296bb051c74c1f",
        "0f19028b479c5cb1c84978c6433a8ac104710047f58b2ef1cf0ea6dbc4a5e086",
    ),
    "modify": (
        "PagerMaid_Plugins-75d9a59ef24e2b51baf121bcc8211e62ae567cd2/",
        "529060b19e9c17bfae0066e2dcd1ed5f36af936fb7adc2d2f0d019f87065a8fe",
        "357e850eddfc6375b607acd48b9dfb4cd420666f7d31182cf59319afdbf6f5c4",
    ),
}

# Both asset templates name an older, redirected GitLab repository.
ASSET_PINS = {
    "pyro": (
        "PagerMaid_Plugins-c1655b32a6220300bfe17e577b3c968853645ff0-c1655b32a6220300bfe17e577b3c968853645ff0/",
        "4bb68302f8f0b68779c34fe1f581f10d1ad49954ebaba19352c61e294264ca3d",
        "fe121382e54022eb0d415bde53ca33667a9b4dba88ffac5711acb43ef5df0831",
    ),
    "modify": (
        "PagerMaid_Plugins-c3ac15017f70067d464bebe46ada87a44e088811-c3ac15017f70067d464bebe46ada87a44e088811/",
        "3eafa3c85b85a4b6ebeb3fcdd7d7f805979b4994b66c8fda7bc520f7ce00e69c",
        "7bbf4694db114115196a88d850c7579ecc22a28513beb3ef5194909cb18914ea",
    ),
}
MAINTENANCE = {
    "telegram_update.py",
    "telegraph_update.py",
    "update_des.py",
    "update_list.py",
    "test.py",
}


def imports(tree):
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                yield alias.name + ":", node.lineno, alias.asname
        elif isinstance(node, ast.ImportFrom):
            module = "." * node.level + (node.module or "")
            for alias in node.names:
                yield f"{module}:{alias.name}", node.lineno, alias.asname


def inventory(archive, backend, bundled=False):
    prefix, expected_index, expected_sources = (ASSET_PINS if bundled else PINS)[
        backend
    ]
    label = "asset/" if bundled else ""
    suffix = ".py" if bundled and backend == "modify" else "/main.py"
    files, sites, decorators = {}, defaultdict(list), []
    digest = hashlib.sha256()
    with ZipFile(archive) as repo, warnings.catch_warnings():
        warnings.simplefilter("ignore", SyntaxWarning)
        index = repo.read(prefix + "list.json")
        if hashlib.sha256(index).hexdigest() != expected_index:
            raise ValueError("Index differs from the pinned catalog")
        catalog = {
            label + row["name"] + suffix: row for row in json.loads(index)["list"]
        }
        for filename in sorted(repo.namelist()):
            if not filename.endswith(".py"):
                continue
            if not filename.startswith(prefix):
                raise ValueError(f"Unexpected repository root for {filename}")
            path = filename[len(prefix) :]
            data = repo.read(filename)
            digest.update(path.encode() + b"\0" + hashlib.sha256(data).digest())
            if label + path in catalog:
                scope = "catalog"
            elif path in MAINTENANCE:
                scope = "maintenance"
            else:
                scope = path.split("/")[0] if "/" in path else "unlisted"
            files[label + path] = label + scope
            tree = ast.parse(data, filename=label + path)
            decorators.extend(decorator_audit.collect(tree, label + path))
            for key, line, alias in imports(tree):
                sites[key].append((label + path, line, alias))
        if digest.hexdigest() != expected_sources or catalog.keys() - files.keys():
            raise ValueError("Source files differ from the pinned repository")
    return files, sites, catalog, decorators


def snapshot(source, backend, targets, samples, python, origins):
    with tempfile.TemporaryDirectory(prefix="pagermaid-legacy-") as tmp:
        root = Path(tmp)
        stage(source, root)
        (root / "plugins/compat_example.py").unlink()
        for name, data in samples.items():
            (root / "plugins" / name).write_bytes(data)
        run = subprocess.run(
            [python, "-I", "-B", "-X", "utf8", str(HERE / "probe.py"), backend],
            input=json.dumps({"targets": targets, "decorator_origins": origins}),
            cwd=root,
            env=child_environment(root),
            check=False,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            timeout=120,
        )
        if run.returncode:
            raise RuntimeError(f"{source}: {run.stdout}{run.stderr}")
        return json.loads((root / "report.json").read_text(encoding="utf-8"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", required=True, choices=PINS)
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument(
        "--asset-archive",
        type=Path,
        help="Also inventory the earlier bundled GitLab catalog",
    )
    parser.add_argument("--reference", required=True, type=Path)
    parser.add_argument("--candidate", required=True, type=Path, help="Explicit historical control tree")
    parser.add_argument("--python", default=sys.executable)
    parser.add_argument(
        "--report",
        type=Path,
        help="Write all import sites, decorator shapes, and both release snapshots as JSON",
    )
    parser.add_argument(
        "--require-all",
        action="store_true",
        help="Also fail on gaps inherited from the reference",
    )
    args = parser.parse_args()
    backend = args.backend
    files, sites, catalog, decorators = inventory(args.archive, backend)
    pins = {"default": PINS[backend]}
    if args.asset_archive:
        pins["asset"] = ASSET_PINS[backend]
        extra_files, extra_sites, extra_catalog, extra_decorators = inventory(
            args.asset_archive, backend, bundled=True
        )
        decorators.extend(extra_decorators)
        files.update(extra_files)
        catalog.update(extra_catalog)
        for key, locations in extra_sites.items():
            sites[key].extend(locations)
    with ZipFile(args.archive) as repo:
        prefix = PINS[backend][0]
        samples = {"1A2B.py": repo.read(prefix + "1A2B/main.py")}
        if backend == "modify":
            samples["hyperlink.py"] = repo.read(prefix + "old_plugins/hyperlink.py")
    sdk = "pyrogram" if backend == "pyro" else "telethon"
    roots = {"pagermaid", "pyromod", sdk, "httpx", "httpx2"}
    scopes = sorted(
        scope for scope in set(files.values()) if not scope.endswith("maintenance")
    )
    targets = sorted(
        key
        for key, locations in sites.items()
        if key.partition(":")[0].split(".")[0] in roots
        and any(files[p] in scopes for p, _, _ in locations)
    )
    candidate = args.candidate
    origins = decorator_audit.framework_origins(decorators)
    ref, actual = [
        snapshot(source, backend, targets, samples, args.python, origins)
        for source in (args.reference, candidate)
    ]
    calls = decorator_audit.compare(
        decorators, files, ref["decorator_api"], actual["decorator_api"]
    )
    differences, missing = [], []
    for key in targets:
        before, after = ref["exports"][key], actual["exports"][key]
        if after is None:
            missing.append(key)
        if before != after:
            differences.append(key)
    print(
        f"{backend} ({sdk} {actual['sdk_version']}), {len(files)} Python files parsed"
    )
    decorator_audit.print_summary(calls)
    for scope in scopes:
        paths = {p for p in files if files[p] == scope}
        used = {k for k in targets if any(p in paths for p, _, _ in sites[k])}
        absent = used.intersection(missing)
        affected = {p for k in absent for p, _, _ in sites[k] if p in paths}
        print(
            f"  {scope}: {len(paths)} files, {len(used) - len(absent)}/{len(used)} imports resolve, "
            f"{len(affected)} affected"
        )
    for key in sorted(set(differences) | set(missing)):
        path, line, _ = min(
            (s for s in sites[key] if files[s[0]] in scopes),
            key=lambda s: (
                files[s[0]] != "catalog",
                files[s[0]] != "old_plugins",
                s[0],
                s[1],
            ),
        )
        before, after = ref["exports"][key], actual["exports"][key]
        detail = (
            "missing in both"
            if before is None and after is None
            else f"{before} -> {after}"
        )
        print(f"  {key} ({path}:{line}): {detail}")
    print(
        "  Reviewed 1A2B callback produced all three expected replies on both releases"
    )
    if backend == "modify":
        print(
            "  Reviewed archived hyperlink callback produced both expected edits on both releases"
        )
        print(
            f"  Archived config[key] access: reference={ref['config_mapping']}, candidate={actual['config_mapping']}"
        )
    print(
        f"  Public lock guards dispatch claims: reference={ref['dispatch_lock']}, candidate={actual['dispatch_lock']}"
    )
    if args.report:
        args.report.write_text(
            json.dumps(
                {
                    "pins": pins,
                    "files": files,
                    "imports": sites,
                    "decorators": calls,
                    "catalog": catalog,
                    "reference": ref,
                    "candidate": actual,
                },
                indent=2,
                ensure_ascii=False,
                sort_keys=True,
            )
            + "\n",
            encoding="utf-8",
        )
    regressions = [key for key in differences if ref["exports"][key] is not None]
    legacy_gap = (
        bool(missing)
        or actual.get("config_mapping") is False
        or calls["counts"]["rejected"] > 0
        or calls["counts"]["builder_review"] > 0
    )
    lock_lost = ref["dispatch_lock"] is True and actual["dispatch_lock"] is not True
    return int(
        bool(
            regressions
            or calls["regressions"]
            or lock_lost
            or (args.require_all and legacy_gap)
        )
    )


if __name__ == "__main__":
    raise SystemExit(main())
