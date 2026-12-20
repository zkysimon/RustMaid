"""Reference-driven inventory of public Python callables. No target is called."""

import ast
import functools
import importlib
import inspect
import re
import sys
from collections import defaultdict
from pathlib import Path
from types import ModuleType

PACKAGES = ("pagermaid", "pyromod")
DEFINITIONS = (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)
MISSING = object()


def public(name):
    return not name.startswith("_") or (name.startswith("__") and name.endswith("__"))


def source_declarations(source, package_init):
    definitions = {}
    aliases = set()
    explicit_exports = set()

    def visit(node, prefix=""):
        if isinstance(node, DEFINITIONS):
            if public(node.name):
                name = prefix + node.name
                definitions[name] = (
                    "class" if isinstance(node, ast.ClassDef) else "function"
                )
                if isinstance(node, ast.ClassDef):
                    for child in node.body:
                        visit(child, name + ".")
            return
        if isinstance(node, (ast.Assign, ast.AnnAssign)):
            targets = node.targets if isinstance(node, ast.Assign) else [node.target]
            for target in targets:
                if not isinstance(target, ast.Name) or not public(target.id):
                    continue
                aliases.add(prefix + target.id)
                if (
                    not prefix
                    and target.id == "__all__"
                    and isinstance(node.value, (ast.List, ast.Tuple, ast.Set))
                ):
                    explicit_exports.update(
                        item.value
                        for item in node.value.elts
                        if isinstance(item, ast.Constant)
                        and isinstance(item.value, str)
                    )
            return
        if (
            isinstance(node, ast.ImportFrom)
            and not prefix
            and (node.level or (node.module or "").split(".")[0] in PACKAGES)
        ):
            aliases.update(
                a.asname for a in node.names if a.asname and public(a.asname)
            )
        # Only descend through statements/exception and match blocks.
        # Function-local helpers and comprehension bindings are private.
        for child in ast.iter_child_nodes(node):
            if isinstance(child, (ast.stmt, ast.ExceptHandler, ast.match_case)):
                visit(child, prefix)

    visit(ast.parse(source.read_text(encoding="utf-8-sig"), filename=str(source)))
    return {
        "definitions": definitions,
        "aliases": sorted(aliases),
        "explicit_exports": sorted(explicit_exports),
        "package": package_init,
    }


def declaration_plan(root):
    """Collect old lookup paths, including conditional declarations but not closures."""
    plan = {}
    for package in PACKAGES:
        for source in sorted((root / package).rglob("*.py")):
            if source.name == "__main__.py":
                continue
            parts = list(source.relative_to(root).with_suffix("").parts)
            package_init = parts[-1] == "__init__"
            if package_init:
                parts.pop()
            plan[".".join(parts)] = source_declarations(source, package_init)
    return plan


def lookup(module, name):
    """Read raw class descriptors so inspecting a property never calls its getter."""
    obj = module
    for component in name.split("."):
        if isinstance(obj, ModuleType):
            # A package may implement a lazy re-export with module __getattr__.
            obj = getattr(obj, component)
        else:
            obj = inspect.getattr_static(obj, component)
    return obj


def error_text(exc):
    message = str(exc).replace(str(Path.cwd()), "<deployment>")
    return f"{type(exc).__name__}: {message}"


def available(obj):
    return callable(obj) or isinstance(
        obj, (classmethod, staticmethod, property, functools.cached_property)
    )


def reference_names(modules, plan, resolve):
    """Include declared names, callable aliases and public package facades.

    For a re-exported or inherited first-party class, compare its original
    methods through that lookup path too. Never enumerate third-party classes.
    """
    names = {}
    classes = defaultdict(set)
    for mod, rule in plan.items():
        names[mod] = set(rule["definitions"])
        module = modules.get(mod)
        if module is None:
            continue
        exports = set(getattr(module, "__all__", ()))
        candidates = set(rule["aliases"]) | exports
        if rule["package"]:
            for name, obj in vars(module).items():
                if public(name) and not isinstance(obj, ModuleType) and available(obj):
                    owner = (
                        obj
                        if inspect.isclass(obj) or inspect.isroutine(obj)
                        else type(obj)
                    )
                    origin = getattr(owner, "__module__", "") or ""
                    if origin.split(".")[0] in PACKAGES:
                        candidates.add(name)
        for name in candidates:
            if not isinstance(name, str):
                continue
            obj, failure = resolve(mod, name)
            if failure:
                # A dynamically generated __all__ may also contain the names
                # of installed plugins (modules, including our fixture). Only a
                # name explicitly declared by the release is unresolved evidence.
                if name in rule["explicit_exports"]:
                    names[mod].add(name)
                continue  # An annotation alone need not create a runtime attribute.
            if available(obj):
                names[mod].add(name)
        for name, kind in rule["definitions"].items():
            if kind != "class":
                continue
            cls, _ = resolve(mod, name)
            if inspect.isclass(cls):
                prefix = name + "."
                classes[cls].update(
                    member[len(prefix) :]
                    for member in names[mod]
                    if member.startswith(prefix)
                )

    for mod in modules:
        for name in list(names[mod]):
            obj, _ = resolve(mod, name)
            if inspect.isclass(obj):
                for base in inspect.getmro(obj):
                    names[mod].update(f"{name}.{m}" for m in classes.get(base, ()))
    return {mod: sorted(items) for mod, items in names.items()}


def signature(obj, detailed=False):
    try:
        sig = inspect.signature(obj, eval_str=False)
    except (ValueError, TypeError) as exc:
        return {"uninspectable": error_text(exc)}
    if detailed:
        parameters = []
        for param in sig.parameters.values():
            row = [param.name, param.kind.name]
            if param.default is not inspect.Parameter.empty:
                value = repr(param.default)
                if isinstance(param.default, str) and param.default == sys.executable:
                    value = "<worker interpreter>"
                elif (
                    isinstance(param.default, Path)
                    and param.default == Path(sys.argv[0]).parent
                ):
                    value = "<entry script directory>"
                row.append(re.sub(r" at 0x[0-9a-fA-F]+(?=>)", "", value))
            parameters.append(row)
        return {"parameters": parameters}
    parameters = [
        p.replace(annotation=inspect.Parameter.empty) for p in sig.parameters.values()
    ]
    text = str(
        sig.replace(parameters=parameters, return_annotation=inspect.Signature.empty)
    )
    # Keep actual defaults, strip process-dependent addresses from sentinel reprs.
    return re.sub(r" at 0x[0-9a-fA-F]+(?=>)", "", text)


def execution(obj):
    if inspect.isasyncgenfunction(obj):
        return "async generator"
    if inspect.iscoroutinefunction(obj):
        return "async"
    if inspect.isgeneratorfunction(obj):
        return "generator"
    return "sync"


def function_shape(obj, detailed=False):
    return {"execution": execution(obj), "signature": signature(obj, detailed)}


def describe(raw, member, registered, detailed=False, handler_types=()):
    if isinstance(raw, (property, functools.cached_property)):
        if isinstance(raw, functools.cached_property):
            return {
                "kind": "cached_property",
                "get": function_shape(raw.func, detailed),
            }
        shape = {"kind": "property"}
        for key, accessor in (
            ("get", raw.fget),
            ("set", raw.fset),
            ("delete", raw.fdel),
        ):
            if accessor is not None:
                shape[key] = function_shape(accessor, detailed)
        return shape
    if isinstance(raw, staticmethod):
        return {"kind": "staticmethod", **function_shape(raw.__func__, detailed)}
    if isinstance(raw, classmethod):
        return {"kind": "classmethod", **function_shape(raw.__func__, detailed)}
    if inspect.isclass(raw):
        # inspect.signature(class) includes generated constructor kwargs (e.g. Pydantic).
        return {"kind": "class", "signature": signature(raw, detailed)}
    if not callable(raw):
        return {"unavailable": f"resolved to non-callable {type(raw).__name__}"}
    if inspect.isroutine(raw):
        return {
            "kind": "method" if member else "function",
            **function_shape(raw, detailed),
        }
    shape = {
        "kind": "callable object",
        "signature": signature(raw, detailed),
        "execution": execution(inspect.getattr_static(type(raw), "__call__")),
    }
    if id(raw) in registered:
        # Public listener registration gave us the actual decorated function.
        # Comparing only CommandHandler.__call__(*args, **kwargs) would miss
        # breaks to the plugin's real call signature.
        shape["handler"] = function_shape(registered[id(raw)], detailed)
    elif handler_types and isinstance(raw, handler_types):
        # This public accessor returns the installed callback without running it.
        shape["handler"] = function_shape(raw.func(), detailed)
    return shape


def inventory(plan, registered, *, importer=importlib.import_module, handler_types=()):
    modules = {}
    module_errors = {}
    for mod in sorted(plan["modules"]):
        try:
            modules[mod] = importer(mod)
        except (Exception, SystemExit) as exc:  # noqa: BLE001 -- report arbitrary import failures
            module_errors[mod] = error_text(exc)

    @functools.cache
    def resolve(mod, name):
        if mod in module_errors:
            return MISSING, f"module failed to import: {module_errors[mod]}"
        try:
            return lookup(modules[mod], name), None
        except (Exception, SystemExit) as exc:  # noqa: BLE001 -- lazy exports may raise during lookup
            return MISSING, error_text(exc)

    if plan["mode"] == "reference":
        names = reference_names(modules, plan["modules"], resolve)
    else:
        names = plan["modules"]

    rows = {}
    for mod, items in names.items():
        for name in items:
            key = f"{mod}:{name}"
            obj, failure = resolve(mod, name)
            if failure:
                rows[key] = {"unavailable": failure}
                continue
            try:
                detailed = plan.get("detailed", False)
                parent, _, attr = name.rpartition(".")
                if detailed and parent and inspect.isroutine(obj):
                    receiver, _ = resolve(mod, parent)
                    if receiver is not MISSING and not isinstance(
                        receiver, (type, ModuleType)
                    ):
                        # An SDK instance may install a closure already bound to
                        # itself. Compare the actual callable visible on the bot.
                        bound = getattr(receiver, attr)
                        rows[key] = {
                            "kind": "instance callable",
                            **function_shape(bound, True),
                        }
                        continue
                rows[key] = describe(
                    obj, bool(parent), registered, detailed, handler_types
                )
            except (Exception, SystemExit) as exc:  # noqa: BLE001 -- isolate introspection failures
                rows[key] = {"unavailable": error_text(exc)}
    return {
        "modules": {mod: module_errors.get(mod) for mod in sorted(names)},
        "symbols": rows,
    }


def sdk_method_plan(roots, importer=importlib.import_module):
    """Inventory the actual bot and specified SDK types after PagerMaid has patched them."""
    modules = {}
    for mod, names in roots.items():
        paths = set()
        module = importer(mod)
        for name in names:
            target = lookup(module, name)
            if inspect.isclass(target):
                paths.add(name)  # The native class constructor is a plugin API too.
            cls = target if inspect.isclass(target) else type(target)
            for base in inspect.getmro(cls):
                if base.__module__.split(".")[0] not in {
                    "pyrogram",
                    "telethon",
                    *PACKAGES,
                }:
                    continue
                for attr, descriptor in vars(base).items():
                    if (not attr.startswith("_") or attr == "__call__") and available(
                        descriptor
                    ):
                        paths.add(f"{name}.{attr}")
        modules[mod] = sorted(paths)
    return {"mode": "candidate", "modules": modules, "detailed": True}


def candidate_plan(reference):
    names = {mod: [] for mod in reference["modules"]}
    for key in reference["symbols"]:
        mod, name = key.split(":", 1)
        names[mod].append(name)
    return {"mode": "candidate", "modules": names}


def same_shape(path, value, other, emit):
    # An opaque baseline callable still has a verifiable binding kind.
    if isinstance(value, dict) and "uninspectable" in value:
        emit(f"BASELINE SIGNATURE UNAVAILABLE {path}: {value['uninspectable']}")
        return True
    if not isinstance(value, dict) or not isinstance(other, dict):
        return value == other
    matches = value.keys() == other.keys()
    for key in value:
        if not same_shape(f"{path}.{key}", value[key], other.get(key, MISSING), emit):
            matches = False
    return matches


def compare_surface(reference, candidate, emit=print):
    """Report by qualified old import path. Additional candidate APIs are welcome."""
    matches = True
    for name, old_error in reference["modules"].items():
        new_error = candidate["modules"].get(name)
        if old_error:
            emit(f"BASELINE MODULE UNAVAILABLE {name}: {old_error}")
        elif new_error or name not in candidate["modules"]:
            emit(f"MISSING MODULE {name}: {new_error or 'not inspected'}")
            matches = False
    for path, old in sorted(reference["symbols"].items()):
        new = candidate["symbols"].get(path, {"unavailable": "not inspected"})
        if "unavailable" in old:
            emit(f"BASELINE SYMBOL UNAVAILABLE {path}: {old['unavailable']}")
            continue
        if "unavailable" in new:
            emit(
                f"MISSING OR NON-CALLABLE {path}: {new['unavailable']}\n  reference {old}"
            )
            matches = False
            continue

        if not same_shape(path, old, new, emit):
            emit(f"CHANGED {path}\n  reference {old}\n  candidate {new}")
            matches = False
    return matches
