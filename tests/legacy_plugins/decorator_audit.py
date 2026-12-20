"""Collect decorator declarations without evaluating published expressions.

A bound shape passes inspect.Signature.bind using inert argument placeholders.
A dynamic shape has an expansion of unknown size or unknown keyword names.
Unresolved identifies an ambiguous receiver or unavailable framework origin.
Other covers named third-party, native SDK and plugin-local decorators.
Option evidence comes from literal lookups in the staged dispatch sources.
"""

import ast
import builtins
import inspect
from collections import Counter
from dataclasses import dataclass
from importlib import import_module
from pathlib import Path


@dataclass(frozen=True)
class Factory:
    origin: str
    call: ast.Call


def dotted(node, names):
    if isinstance(node, ast.Name):
        if node.id in names:
            return names[node.id]
        return "builtins." + node.id if hasattr(builtins, node.id) else None
    if isinstance(node, ast.Attribute):
        parent = dotted(node.value, names)
        if isinstance(parent, str):
            return parent + "." + node.attr
    return None


def call_shape(call):
    if call is None:
        # @name is an implicit call with the decorated object as its argument.
        return {
            "positional": 1,
            "keywords": [],
            "dynamic_args": False,
            "dynamic_kwargs": False,
        }
    count, keywords = 0, []
    dynamic_args = dynamic_kwargs = False
    invalid = None
    for arg in call.args:
        if not isinstance(arg, ast.Starred):
            count += 1
        elif isinstance(arg.value, (ast.Tuple, ast.List)) and not any(
            isinstance(el, ast.Starred) for el in arg.value.elts
        ):
            count += len(arg.value.elts)
        else:
            dynamic_args = True
    for kw in call.keywords:
        if kw.arg is not None:
            keywords.append(kw.arg)
        elif isinstance(kw.value, ast.Dict) and all(
            isinstance(key, ast.Constant) and isinstance(key.value, str)
            for key in kw.value.keys
        ):
            # Repeated keys within one literal dictionary have already collapsed.
            keywords.extend(dict.fromkeys(key.value for key in kw.value.keys))
        elif isinstance(kw.value, ast.Dict) and any(
            isinstance(key, ast.Constant) and not isinstance(key.value, str)
            for key in kw.value.keys
        ):
            invalid = "unpacked keyword names must be strings"
        else:
            dynamic_kwargs = True
    return {
        "invalid": invalid,
        "positional": count,
        "keywords": sorted(keywords),
        "dynamic_args": dynamic_args,
        "dynamic_kwargs": dynamic_kwargs,
    }


def collect(tree, path):
    """Follow imports, simple aliases, named factories and listener-produced handlers."""
    rows = []
    local_classes = set()

    def block(statements, names):
        for node in statements:
            if isinstance(node, (ast.ImportFrom, ast.Import)):
                for alias in node.names:
                    if alias.name == "*":
                        names.update(dict.fromkeys(names))
                        continue
                    if isinstance(node, ast.Import):
                        first = alias.name.split(".")[0]
                        names[alias.asname or first] = (
                            alias.name if alias.asname else first
                        )
                    else:
                        name = alias.asname or alias.name
                        names[name] = (
                            "." * node.level + (node.module or "") + "." + alias.name
                        )
            elif isinstance(
                node, (ast.Assign, ast.AnnAssign, ast.AugAssign, ast.Delete)
            ):
                if isinstance(node, ast.AnnAssign) and node.value is None:
                    continue  # A module-level annotation alone does not replace a handler.
                targets = (
                    node.targets
                    if isinstance(node, (ast.Assign, ast.Delete))
                    else [node.target]
                )
                value = getattr(node, "value", None)
                target = dotted(value, names)
                if isinstance(value, ast.Call):
                    callee = dotted(value.func, names)
                    if isinstance(callee, str):
                        target = (
                            callee
                            if callee in local_classes
                            else Factory(callee, value)
                        )
                for item in targets:
                    if isinstance(item, ast.Name):
                        names[item.id] = (
                            None
                            if isinstance(node, (ast.AugAssign, ast.Delete))
                            else target
                        )
                    elif isinstance(item, (ast.List, ast.Tuple)):
                        for part in ast.walk(item):
                            if isinstance(part, ast.Name) and isinstance(
                                part.ctx, ast.Store
                            ):
                                names[part.id] = None
            elif isinstance(
                node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)
            ):
                result = "<local>." + node.name
                for dec in node.decorator_list:
                    call = dec if isinstance(dec, ast.Call) else None
                    head = call.func if call else dec
                    target = dotted(head, names)
                    form = "factory" if call else "bare"
                    if isinstance(target, Factory):
                        if call is None:
                            target, call, form = (
                                target.origin,
                                target.call,
                                "named_factory",
                            )
                        else:
                            target = None
                    spelling = (
                        ast.unparse(head)
                        if isinstance(head, (ast.Attribute, ast.Name))
                        else "<expression>"
                    )
                    rows.append(
                        {
                            "path": path,
                            "line": dec.lineno,
                            "spelling": spelling,
                            "origin": target,
                            "form": form,
                            **call_shape(call),
                        }
                    )
                    if len(node.decorator_list) == 1 and target:
                        result = target + "(...)(callback)" if call else target
                    else:
                        result = None
                names[node.name] = result
                inner = names.copy()
                if isinstance(node, ast.ClassDef):
                    local_classes.add(result)
                else:
                    # Python treats assignments anywhere in a function as local.
                    # Mask potentially shadowed outer bindings before scanning nested decorators.
                    for item in ast.walk(node):
                        if isinstance(item, ast.arg):
                            inner[item.arg] = None
                        elif isinstance(item, ast.alias):
                            inner[item.asname or item.name.split(".")[0]] = None
                        elif isinstance(item, ast.Name) and isinstance(
                            item.ctx, ast.Store
                        ):
                            inner[item.id] = None
                block(node.body, inner)
            elif isinstance(node, ast.If):
                paths = []
                for branch in (node.body, node.orelse):
                    branch_names = names.copy()
                    block(branch, branch_names)
                    paths.append(branch_names)
                merge_paths(names, paths)
            elif isinstance(node, (ast.Try, getattr(ast, "TryStar", ast.Try))):
                normal = names.copy()
                block(node.body, normal)
                # A handler may start after a partially evaluated try body.
                exceptional = {
                    key: val if normal.get(key) == val else None
                    for key, val in names.items()
                }
                block(node.orelse, normal)
                paths = [normal]
                for handler in node.handlers:
                    branch_names = exceptional.copy()
                    if handler.name:
                        branch_names[handler.name] = None
                    block(handler.body, branch_names)
                    paths.append(branch_names)
                merge_paths(names, paths)
                block(node.finalbody, names)
            else:
                branches = [getattr(node, key, []) for key in ("body", "orelse")]
                branches.extend(item.body for item in getattr(node, "cases", []))
                inner = names.copy()
                assigned = [getattr(node, "target", None)]
                assigned.extend(
                    item.optional_vars for item in getattr(node, "items", [])
                )
                for target in assigned:
                    if target:
                        for item in ast.walk(target):
                            if isinstance(item, ast.Name) and isinstance(
                                item.ctx, ast.Store
                            ):
                                inner[item.id] = None
                paths = [names.copy()]
                for branch in branches:
                    if branch:
                        branch_names = inner.copy()
                        block(branch, branch_names)
                        paths.append(branch_names)
                if len(paths) > 1:
                    merge_paths(names, paths)

    def merge_paths(names, paths):
        for key in set().union(*(p.keys() for p in paths)):
            value = paths[0].get(key)
            names[key] = value if all(p.get(key) == value for p in paths[1:]) else None

    block(tree.body, {})
    return rows


def parameters(function):
    return [
        (p.name, p.kind.name, p.default is inspect.Parameter.empty)
        for p in inspect.signature(function).parameters.values()
    ]


def framework_origins(sites):
    return sorted(
        {
            row["origin"].partition("(...)(callback)")[0]
            for row in sites
            if row["origin"] and row["origin"].startswith("pagermaid.")
        }
    )


def prepare_contract(backend, command, exports, resolve, origins):
    """Inspect deployed decorators and observed re-exports without calling them."""
    module = import_module("pagermaid.listener")
    functions = {"listener": module.listener, "sub_command": command.sub_command}
    if hasattr(module, "raw_listener"):
        functions["raw_listener"] = module.raw_listener

    missing = object()
    roots = {
        key.rstrip(":").replace(":", "."): resolve(key)
        if value is not None
        else missing
        for key, value in exports.items()
        if key.partition(":")[0].split(".")[0] == "pagermaid"
    }
    aliases, alias_signatures, known = {}, {}, []
    for path in origins:
        root = max(
            (key for key in roots if path == key or path.startswith(key + ".")),
            key=len,
            default=None,
        )
        if root is None:
            continue
        obj = roots[root]
        for member in path[len(root) :].split("."):
            if not member or obj is missing:
                continue
            if inspect.ismodule(obj):
                obj = getattr(
                    obj, member, missing
                )  # Includes PagerMaid's legacy lazy exports.
            else:
                obj = inspect.getattr_static(obj, member, missing)
            if isinstance(obj, (staticmethod, classmethod)):
                obj = obj.__func__
        if obj is missing or not callable(obj):
            continue
        known.append(path)
        for name, function in functions.items():
            if obj is function or (
                inspect.isfunction(obj) and inspect.unwrap(obj) is function
            ):
                aliases[path] = name
                if obj is not function:
                    alias_signatures[path] = parameters(obj)
    result = {
        "aliases": aliases,
        "alias_signatures": alias_signatures,
        "known_callables": known,
        "signatures": {name: parameters(fn) for name, fn in functions.items()},
    }
    reads, drops = option_accesses()
    result["literal_option_reads"] = reads
    result["removed_keys"] = sorted(drops)
    if backend == "modify":
        from telethon import events

        result["native_builder_parameters"] = {
            cls.__name__: parameters(cls)
            for cls in (events.NewMessage, events.MessageEdited)
        }
    return result


def option_accesses():
    """Literal reads and discarded options in the release's two dispatch source files."""
    reads, drops = {}, set()
    for filename in ("pagermaid/listener.py", "pagermaid/_dispatch.py"):
        if not Path(filename).is_file():
            continue
        tree = ast.parse(Path(filename).read_bytes(), filename=filename)
        parents = {
            child: node
            for node in ast.walk(tree)
            for child in ast.iter_child_nodes(node)
        }
        for node in ast.walk(tree):
            match node:
                case ast.Call(
                    func=ast.Attribute(
                        value=ast.Name(id=("args" | "options")),
                        attr=("get" | "pop" | "setdefault"),
                    ),
                    args=[ast.Constant(value=str() as key), *_],
                ):
                    if not isinstance(parents.get(node), ast.Expr):
                        reads.setdefault(key, []).append([filename, node.lineno])
                case ast.Subscript(
                    value=ast.Name(id=("args" | "options")),
                    slice=ast.Constant(value=str() as key),
                ):
                    if isinstance(node.ctx, ast.Load):
                        reads.setdefault(key, []).append([filename, node.lineno])
                    elif isinstance(node.ctx, ast.Del):
                        drops.add(key)
                case ast.Assign(
                    targets=[ast.Name(id="_LISTENER_OPTIONS")], value=ast.Set(elts=keys)
                ):
                    drops.update(
                        item.value for item in keys if isinstance(item, ast.Constant)
                    )
                case ast.For(target=ast.Name(id=var), iter=ast.Tuple(elts=keys)):
                    # v1.5.14 Modify deletes these keys before forwarding **args to Telethon.
                    if any(
                        ast.unparse(n) == f"del args[{var}]"
                        for n in ast.walk(node)
                        if isinstance(n, ast.Delete)
                    ):
                        drops.update(
                            item.value
                            for item in keys
                            if isinstance(item, ast.Constant)
                        )
    return reads, drops


def method(origin, aliases):
    if not origin:
        return None
    if origin.endswith("(...)(callback).sub_command"):
        parent = method(origin.removesuffix("(...)(callback).sub_command"), aliases)
        return "sub_command" if parent in {"listener", "sub_command"} else None
    return aliases.get(origin)


def bind(params, positional, keys):
    sig = inspect.Signature(
        inspect.Parameter(
            name,
            getattr(inspect.Parameter, kind),
            default=inspect.Parameter.empty if required else None,
        )
        for name, kind, required in params
    )
    marker = object()
    if len(keys) != len(set(keys)):
        return "duplicate keyword"
    try:
        sig.bind(*([marker] * positional), **dict.fromkeys(keys, marker))
    except TypeError as exc:
        return str(exc)
    return None


def assess(row, contract):
    origin = row["origin"]
    kind = method(origin, contract["aliases"])
    if not kind:
        unknown = (
            origin is None
            or origin.startswith(".")
            or ("(...)(callback)" in origin and origin.endswith(".sub_command"))
        )
        if (
            origin
            and origin.startswith("pagermaid.")
            and origin not in contract["known_callables"]
        ):
            unknown = True
        if unknown:
            reason = (
                "ambiguous or dynamic decorator expression"
                if not origin
                else "origin unavailable or unconfirmed"
            )
            return {"status": "unresolved", "reason": reason}
        return {"status": "other"}
    info = {"method": kind}
    if row.get("invalid"):
        return {**info, "status": "rejected", "reason": row["invalid"]}
    if row["dynamic_args"] or row["dynamic_kwargs"]:
        return {**info, "status": "dynamic"}
    keys = row["keywords"]
    signature = contract["alias_signatures"].get(origin, contract["signatures"][kind])
    error = bind(signature, row["positional"], keys)
    if kind == "sub_command" and error is None:
        error = bind(contract["signatures"]["listener"], 0, ["__parent_command", *keys])
    if error:
        return {**info, "status": "rejected", "reason": error}
    if kind != "raw_listener":
        explicit = set(contract["literal_option_reads"]) | {
            name
            for name, kind, _ in contract["signatures"]["listener"]
            if kind in {"POSITIONAL_OR_KEYWORD", "KEYWORD_ONLY"}
        }
        remaining = set(keys) - explicit
        # Telethon receives the remaining non-framework keywords. Never instantiate an event.
        for name, params in contract.get("native_builder_parameters", {}).items():
            if error := bind(
                params, 0, sorted(set(keys) - set(contract["removed_keys"]))
            ):
                return {
                    **info,
                    "status": "builder_review",
                    "builder": name,
                    "reason": error,
                }
        if "native_builder_parameters" in contract:
            remaining &= set(contract["removed_keys"])
        if remaining:
            info["without_explicit_read"] = sorted(remaining)
    return {**info, "status": "bound"}


def compare(rows, files, reference, candidate):
    statuses = ("bound", "dynamic", "rejected", "builder_review", "unresolved", "other")
    counts = {key: 0 for key in statuses}
    reference_counts = counts.copy()
    scopes, methods, records, regressions = {}, Counter(), [], []
    option_changes = []
    shapes, unverified = Counter(), Counter()
    methods_by_scope, spellings = {}, {}
    expansions = {"dynamic_args": 0, "dynamic_kwargs": 0}
    for row in rows:
        before, after = assess(row, reference), assess(row, candidate)
        item = {
            **row,
            "scope": files[row["path"]],
            "reference": before,
            "candidate": after,
        }
        records.append(item)
        status = after["status"]
        reference_counts[before["status"]] += 1
        counts[status] += 1
        scopes.setdefault(item["scope"], Counter())[status] += 1
        if "method" in after:
            kind = after["method"]
            methods[kind] += 1
            shape = (
                kind,
                row["positional"],
                tuple(row["keywords"]),
                row["dynamic_args"],
                row["dynamic_kwargs"],
            )
            shapes[shape] += 1
            methods_by_scope.setdefault(item["scope"], Counter())[kind] += 1
            spellings.setdefault(kind, Counter())[row["spelling"]] += 1
            for key in expansions:
                expansions[key] += int(row[key])
            unverified.update(after.get("without_explicit_read", []))
        if before["status"] == status == "bound":
            old = set(before.get("without_explicit_read", ()))
            new = set(after.get("without_explicit_read", ()))
            if old != new:
                option_changes.append(
                    {
                        "path": row["path"],
                        "line": row["line"],
                        "new_explicit_reads": sorted(old - new),
                        "lost_explicit_reads": sorted(new - old),
                    }
                )
        if before["status"] == "bound" and status in {
            "builder_review",
            "rejected",
            "unresolved",
            "other",
        }:
            regressions.append([row["path"], row["line"]])
    return {
        "counts": counts,
        "reference_counts": reference_counts,
        "by_scope": scopes,
        "methods": methods,
        "unique_shapes": len(shapes),
        "shapes": [
            {
                "method": kind,
                "positional": n,
                "keywords": keys,
                "dynamic_args": star,
                "dynamic_kwargs": kwstar,
                "count": count,
            }
            for (kind, n, keys, star, kwstar), count in sorted(shapes.items())
        ],
        "methods_by_scope": methods_by_scope,
        "spellings": spellings,
        "unverified_options": unverified,
        "expansions": expansions,
        "sites": records,
        "regressions": regressions,
        "option_access_changes": option_changes,
    }


def print_summary(report):
    counts = report["counts"]
    methods = ", ".join(f"{name}={n}" for name, n in sorted(report["methods"].items()))
    print(
        f"  Decorators: {len(report['sites'])} expressions, {methods}, {report['unique_shapes']} call shapes"
    )
    print(
        "  "
        + ", ".join(
            f"{key}={value}"
            for key, value in {**counts, **report["expansions"]}.items()
        )
    )
    if report["reference_counts"] != counts:
        print(
            "  Reference: "
            + ", ".join(f"{k}={v}" for k, v in report["reference_counts"].items())
        )
    for change in report["option_access_changes"]:
        print(
            f"  {change['path']}:{change['line']}: explicit option reads added {change['new_explicit_reads']}, removed {change['lost_explicit_reads']}"
        )
    for site in report["sites"]:
        result = site["candidate"]
        if result["status"] in {"rejected", "builder_review"} or result.get(
            "without_explicit_read"
        ):
            detail = result.get("reason") or "no explicit option read for " + ", ".join(
                result["without_explicit_read"]
            )
            print(f"  {site['path']}:{site['line']} @{site['spelling']}: {detail}")
