"""Bind the call shapes collected from verified ZIPs in real worker plugin scopes."""
import ast
import hashlib
import inspect
import io
import json
import os
import sys
import warnings
from functools import cache
from importlib.metadata import version
from pathlib import Path
from zipfile import ZipFile

import _pinned_decorator_audit as static_inventory

HERE = Path(__file__).parent
MARKER = object()
observations = {}

# LF-normalized module sources in TeamPGM/Telethon e0143b4d (layer 233).
# MessageEdited inherits its constructor from NewMessage.
TELETHON_SOURCES = {
    "telethon.events.common": "a674b9c4f67ebdd61794cb133f67bc54bc99d65364ab171b87669e933e5e97be",
    "telethon.events.newmessage": "46e8e9950cb747ccdbd7c54f4b505b089732464fff91b65fc9661fa0a175822e",
    "telethon.events.messageedited": "222c03a1dcd262a0d381bc4bd1860f1819d89f12560f3a1b838950dcef25586d",
}


def verified_bytes(directory, pin):
    path = directory / pin["archive"]
    with path.open("rb") as stream:
        payload = stream.read(pin["bytes"] + 1)
    digest = hashlib.sha256(payload).hexdigest()
    if len(payload) != pin["bytes"] or digest != pin["sha256"]:
        raise ValueError(f"{path}: size or SHA-256 differs from pinned ZIP")
    return payload, {"archive": pin["archive"], "asset": pin["asset"], "bytes": len(payload), "sha256": digest}


def scan(payload, pin, aliases):
    rows = []
    expressions = files = 0
    with ZipFile(io.BytesIO(payload)) as archive, warnings.catch_warnings():
        warnings.simplefilter("ignore", SyntaxWarning)
        for name in sorted(archive.namelist()):
            if not name.endswith(".py"):
                continue
            files += 1
            _, path = name.split("/", 1)
            if pin["asset"]:
                path = "asset/" + path
            tree = ast.parse(archive.read(name), filename=path)
            decorators = static_inventory.collect(tree, path)
            expressions += len(decorators)
            for row in decorators:
                target = static_inventory.method(row["origin"], aliases)
                if target is not None:
                    rows.append({**row, "method": target})
    # Canonical rows from the original check.inventory + decorator_audit.method.
    encoded = json.dumps(rows, sort_keys=True, separators=(",", ":")).encode()
    digest = hashlib.sha256(encoded).hexdigest()
    if (files, expressions, digest) != (pin["python_files"], pin["expressions"], pin["sites_sha256"]):
        raise ValueError(f"{pin['archive']}: decorator inventory differs from pinned sites")
    return rows, {"python_files": files, "expressions": expressions, "sites_sha256": digest}


@cache
def inventory():
    if Path(static_inventory.__file__).resolve() != (HERE / "_pinned_decorator_audit.py").resolve():
        raise RuntimeError("the worker did not import the staged Git-pinned AST collector")
    plan = json.loads((HERE / "declaration-plan.json").read_bytes())
    directory = Path(plan["directory"])
    # Authenticate all four inputs before parsing any Python. Scan those same bytes.
    payloads = {
        pin["archive"]: verified_bytes(directory, pin)
        for pair in plan["archives"].values() for pin in pair
    }
    catalogs = {}
    for dialect, pins in plan["archives"].items():
        reference = plan["catalogs"][dialect]
        rows, receipts = [], []
        for pin in pins:
            payload, archive_receipt = payloads.pop(pin["archive"])
            sites, site_receipt = scan(payload, pin, reference["reference_methods"])
            receipts.append({**archive_receipt, **site_receipt})
            rows.extend({**site, "archive": pin["archive"]} for site in sites)
        catalogs[dialect] = reference, rows, receipts
    return catalogs


def framework_options():
    # Parse just the trusted reference's option names. The listener module itself
    # is never imported. Intersecting with candidate builder parameters would
    # incorrectly hide historically forwarded keys rejected by the candidate.
    tree = ast.parse((HERE / "modify-listener.txt").read_bytes())
    (option_set,) = [
        node.value for node in tree.body
        if isinstance(node, ast.Assign)
        and any(isinstance(t, ast.Name) and t.id == "_LISTENER_OPTIONS" for t in node.targets)
    ]
    if not isinstance(option_set, ast.Set) or not all(
        isinstance(node, ast.Constant) and isinstance(node.value, str) for node in option_set.elts
    ):
        raise ValueError("invalid reference Modify framework option set")
    return {node.value for node in option_set.elts}


def signature(get_callable):
    try:
        return inspect.signature(get_callable(), eval_str=False), None
    except (Exception, SystemExit) as exc:
        return None, f"{type(exc).__name__}: {exc}"


def builder(resolve, name):
    actual = resolve("telethon.events", name)
    defining_module = "telethon.events." + name.lower()
    if (
        not inspect.isclass(actual) or actual.__module__ != defining_module
        or actual is not getattr(resolve(defining_module), name)
    ):
        raise ValueError(f"scoped telethon.events.{name} differs from the pinned native class")
    return actual


def bind(method_signature, positional, keys):
    sig, error = method_signature
    if error is not None:
        return error
    if len(keys) != len(set(keys)):
        return "duplicate keyword"
    try:
        sig.bind(*([MARKER] * positional), **dict.fromkeys(keys, MARKER))
    except TypeError as exc:
        return str(exc)
    return None


def check_site(site, signatures, removed):
    name = site["method"]
    keys = site["keywords"]
    calls = {name: (site["positional"], keys)}
    listener_keys = keys
    if name == "sub_command":
        listener_keys = ["__parent_command", *keys]
        calls["listener"] = (0, listener_keys)
    result = dict(site)
    if removed is not None:
        forwarded = [key for key in listener_keys if key not in removed]
        result["builder_keywords"] = forwarded
        for label in ("NewMessage", "MessageEdited"):
            calls[label] = (0, forwarded)
    invalid = site.get("invalid")
    if site["dynamic_args"] or site["dynamic_kwargs"]:
        invalid = "indeterminate argument expansion"
    result["checks"] = {
        label: invalid or bind(signatures[label], size, names)
        for label, (size, names) in calls.items()
    }
    return result


def record(dialect, assigned, resolve, register_parent):
    guard = sys.modules.get("sitecustomize")
    guard_path = (HERE / "sitecustomize.py").resolve()
    if not getattr(guard, "active", False) or Path(guard.__file__).resolve() != guard_path:
        raise RuntimeError("offline startup hook was not installed")
    guard.inspecting = True
    if dialect != assigned or dialect in observations:
        raise RuntimeError(f"unexpected worker plugin scope {dialect!r}/{assigned!r}")
    reference, sites, archives = inventory()[dialect]
    sdk = "telethon" if dialect == "modify" else "pyrogram"
    sdk_version = resolve(sdk).__version__
    if version(sdk) != sdk_version or sdk_version != reference["sdk_version"]:
        raise RuntimeError(f"expected {sdk} {reference['sdk_version']}, found {sdk_version}")

    signatures = {}
    for origin, name in reference["reference_methods"].items():
        module, attr = origin.rsplit(".", 1)
        signatures[name] = signature(lambda: resolve(module, attr))
    # Obtain the actual bound receiver through normal Rust-host registration.
    signatures["sub_command"] = signature(lambda: register_parent().sub_command)
    removed = None
    provenance = {"sdk": sdk, "version": sdk_version}
    if dialect == "modify":
        if resolve("telethon.tl.alltlobjects").LAYER != 233:
            raise RuntimeError("expected Telethon TL layer 233")
        source_digests = {}
        for name, expected in TELETHON_SOURCES.items():
            source = Path(resolve(name).__file__).read_bytes().replace(b"\r\n", b"\n")
            source_digests[name] = hashlib.sha256(source).hexdigest()
            if source_digests[name] != expected:
                raise RuntimeError(f"{name}: source differs from pinned Telethon builder distribution")
        provenance.update(layer=233, builder_commit="e0143b4d8750b67da638b1f3a55881477ddeed9d",
                          source_sha256=source_digests)
        removed = framework_options()
        for name in ("NewMessage", "MessageEdited"):
            signatures[name] = signature(lambda: builder(resolve, name))
    observations[dialect] = {
        "sdk": provenance,
        "verified_archives": archives,
        "reference_consumed_options": sorted(removed) if removed is not None else None,
        "signatures": {name: {"signature": str(sig) if sig is not None else None, "error": error}
                       for name, (sig, error) in signatures.items()},
        "declarations": [check_site(site, signatures, removed) for site in sites],
    }
    if len(observations) == 2:
        with (HERE / "observations.json").open("x", encoding="utf-8") as stream:
            json.dump({"pid": os.getpid(), "python": sys.version, "platform": sys.platform,
                       "dialects": observations}, stream)
