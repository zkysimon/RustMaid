"""Select plugin dialects without importing plugins and bind imports to their code."""

import ast
import builtins
import importlib
import json
import logging
import sys
from dataclasses import dataclass
from importlib.util import resolve_name
from itertools import chain
from types import ModuleType

_NAMESPACES = {
    "pagermaid": "pagermaid_compat.modify",
    "pyromod": "pagermaid_compat.modify_pyromod",
}
_NATIVE = {"telethon": "modify", "pyrogram": "pyro"}
_MODIFY_OPTIONS = {
    "support_inline",
    "chats",
    "blacklist_chats",
    "from_users",
    "forwards",
    "func",
}
_LOG = logging.getLogger(__name__)


@dataclass(frozen=True)
class Dialect:
    name: str
    neutral: bool = False


def _qualified(node, aliases):
    attributes = []
    while isinstance(node, ast.Attribute):
        attributes.append(node.attr)
        node = node.value
    if not isinstance(node, ast.Name):
        return ""
    return ".".join((aliases.get(node.id, node.id), *reversed(attributes)))


class _Evidence:
    def __init__(self):
        self.native = set()
        self.api = set()
        self.shapes = set()
        self.imports = set()
        self.declared = False
        self.initializer_signals = ()

    def reference(self, path):
        root, _, tail = path.partition(".")
        self.imports.add(
            "plugins." + tail.partition(".")[0] if root == "plugins" else root
        )
        if root in _NATIVE:
            self.native.add(_NATIVE[root])
        if path == "pagermaid.listener.raw_listener":
            self.api.add("pyro")
        if path in {
            "pagermaid.listener.config",
            "pagermaid.utils.obtain_message",
            "pagermaid.utils.attach_log",
            "pagermaid.modules.prune.selfprune",
        }:
            self.api.add("modify")

    def read(self, source, filename, package):
        try:
            tree = ast.parse(source, filename)
        except (SyntaxError, ValueError, RecursionError):
            # The real import will report the error when this module is requested.
            return
        aliases = {}
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for item in node.names:
                    root = item.name.partition(".")[0]
                    aliases[item.asname or root] = item.name if item.asname else root
                    self.reference(item.name)
            elif isinstance(node, ast.ImportFrom):
                try:
                    base = resolve_name("." * node.level + (node.module or ""), package)
                except ImportError:
                    continue
                for item in node.names:
                    path = f"{base}.{item.name}"
                    aliases[item.asname or item.name] = path
                    self.reference(path)
        for node in ast.walk(tree):
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                self.callback(node, aliases)
            elif isinstance(node, ast.Call) and node.args:
                func = _qualified(node.func, aliases)
                arg = node.args[0]
                if (
                    func in {"importlib.import_module", "__import__"}
                    and isinstance(arg, ast.Constant)
                    and isinstance(arg.value, str)
                    and not arg.value.startswith(".")
                ):
                    self.reference(arg.value)

    def callback(self, node, aliases):
        args = [a.arg for a in (*node.args.posonlyargs, *node.args.args)]
        listener = False
        for decorator in node.decorator_list:
            call = decorator if isinstance(decorator, ast.Call) else None
            name = _qualified(call.func if call else decorator, aliases)
            receiver, _, method = name.rpartition(".")
            if receiver in {
                "bot",
                "pagermaid.bot",
                "pagermaid.services.bot",
                "pagermaid.dependence.bot",
            }:
                if method == "on":
                    self.api.add("modify")
                elif method in {"on_message", "on_edited_message", "on_raw_update"}:
                    self.api.add("pyro")
            if receiver in {
                "pagermaid.hook.Hook",
                "pagermaid.scheduler",
                "pagermaid.dependence.scheduler",
                "pagermaid.services.scheduler",
            }:
                self.declared = True
            if (
                name
                not in {
                    "listener",
                    "pagermaid.listener",
                    "pagermaid.listener.listener",
                    "raw_listener",
                    "pagermaid.listener.raw_listener",
                }
                and method != "sub_command"
            ):
                continue
            listener = self.declared = True
            if name.endswith("raw_listener"):
                self.api.add("pyro")
            if call and any(kw.arg in _MODIFY_OPTIONS for kw in call.keywords):
                self.api.add("modify")

        if not listener:
            # Old plugins also pass undecorated callbacks to registration helpers.
            if (
                isinstance(node, ast.AsyncFunctionDef)
                and not node.decorator_list
                and args == ["context"]
                and "pagermaid" in self.imports
            ):
                self.shapes.add("modify")
            return
        message_args = {"context", "event", "message", "msg"} & set(args)
        for use in ast.walk(node):
            if not (
                isinstance(use, ast.Attribute)
                and isinstance(use.value, ast.Name)
                and use.value.id in message_args
            ):
                continue
            if use.attr in {
                "chat_id",
                "sender_id",
                "get_sender",
                "get_reply_message",
                "pattern_match",
                "raw_text",
                "respond",
            }:
                self.api.add("modify")
            if use.attr in {
                "from_user",
                "reply_to_message",
                "sender_chat",
                "matches",
                "reply_text",
            }:
                self.api.add("pyro")
        if len(args) == 1 and args[0] in {"context", "event"}:
            self.shapes.add("modify")
        elif message_args:
            # Both catalogs also use (message) and (client, message).
            self.shapes.add("pyro")


def _repo_origin(path):
    # A symlink to a historical checkout retains its provenance after installation.
    resolved = path.resolve()
    directory = resolved if resolved.is_dir() else resolved.parent
    for part in reversed(directory.parts):
        part = part.casefold()
        base, _, revision = part.rpartition("-")
        if len(revision) >= 7 and all(c in "0123456789abcdef" for c in revision):
            part = base
        part = part.replace("-", "_")
        if part in {"pagermaid_plugins", "old_plugins", "keyword_func"}:
            return "modify"
        if part == "pagermaid_plugins_pyro":
            return "pyro"
    return None


def _read_dialects(filename):
    try:
        data = json.loads(filename.read_text(encoding="utf-8-sig"))
    except FileNotFoundError:
        return {}
    except (OSError, ValueError) as error:
        _LOG.warning("Cannot read %s: %s", filename, error)
        return {}
    if not isinstance(data, dict):
        _LOG.warning("Expected a plugin name to dialect mapping in %s", filename)
        return {}
    return {k: v for k, v in data.items() if v in ("modify", "pyro")}


class PluginDialects:
    """Overrides and catalog provenance are snapshots for one loader generation."""

    def __init__(self, directory, overrides=None):
        data = directory.parent / "data"
        self.settings = _read_dialects(data / "plugin_origins.json")
        self.settings.update(_read_dialects(data / "plugin_dialects.json"))
        if isinstance(overrides, dict):
            self.settings.update(
                (k, v) for k, v in overrides.items() if v in ("pyro", "modify")
            )
        self.sources = {}
        self.detected = {}
        self.evidence = {}
        self.origins = {}
        self._legacy = None
        self._checked_legacy = False

    def source(self, path):
        # Classification and execution must agree even if an installer atomically
        # replaces the file between those steps.
        if path not in self.sources:
            self.sources[path] = path.read_bytes()
        return self.sources[path]

    def detect(self, stem, path):
        """Return a source/provenance decision, or None for an unmarked helper."""
        if stem not in self.detected:
            self.detected[stem] = self._detect(stem, path)
        return self.detected[stem]

    def analyze(self, stem, path):
        if stem in self.evidence:
            return self.evidence[stem]
        evidence = self.evidence[stem] = _Evidence()
        if path.name == "__init__.py" or path.is_dir():
            directory = path.parent if path.name == "__init__.py" else path
            children = directory.rglob("*.py")
            files = (
                chain((path,), (file for file in children if file != path))
                if path.is_file()
                else children
            )
        else:
            directory, files = None, (path,)
        for file in files:
            try:
                source = self.source(file)
            except OSError:
                continue
            package = "plugins"
            if directory is not None:
                package = ".".join(
                    ("plugins", stem, *file.parent.relative_to(directory).parts)
                )
            evidence.read(source, str(file), package)
            if directory is not None and file == path:
                evidence.initializer_signals = (
                    evidence.native.copy(),
                    evidence.api.copy(),
                )
        return evidence

    def provenance(self, stem, path):
        if stem not in self.origins:
            origin = self.settings.get(stem) or _repo_origin(path)
            self.origins[stem] = Dialect(origin) if origin else None
        return self.origins[stem]

    def _detect(self, stem, path):
        origin = self.provenance(stem, path)
        if stem in self.settings:
            return origin
        evidence = self.analyze(stem, path)
        for signals in (*evidence.initializer_signals, evidence.native, evidence.api):
            if len(signals) == 1:
                return Dialect(next(iter(signals)))
            if signals:
                return origin or self.default(ambiguous=True)
        # The historical GitLab plugin repository also hosted a Pyro branch.
        # A directory name is weaker provenance than an actual SDK import.
        if origin:
            return origin
        if evidence.shapes == {"modify"}:
            return Dialect("modify")
        if evidence.shapes or evidence.declared:
            return self.default(ambiguous=bool(evidence.shapes))
        return None

    def helper_owners(self, plugins, roots, bare):
        """A flat helper may be discovered before the sole plugin that imports it."""
        choices = {
            name: self.detect(name, roots[name]) for name in plugins if name in roots
        }
        dependencies = {}
        for name in choices:
            refs = self.analyze(name, roots[name]).imports
            dependencies[name] = {
                ref.removeprefix("plugins.")
                for ref in refs
                if ref.startswith("plugins.") or ref in bare
            }
        owners = {name: set() for name, choice in choices.items() if choice is None}
        pending = [(name, choice.name) for name, choice in choices.items() if choice]
        while pending:
            name, dialect = pending.pop()
            for dep in dependencies[name]:
                if dep in owners and dialect not in owners[dep]:
                    owners[dep].add(dialect)
                    pending.append((dep, dialect))
        return {
            name: Dialect(next(iter(values))) if len(values) == 1 else self.default()
            for name, values in owners.items()
            if values
        }

    def default(self, *, ambiguous=False):
        if not self._checked_legacy:
            from .session import legacy_default

            self._legacy = legacy_default()
            self._checked_legacy = True
        if self._legacy == "modify":
            return Dialect("modify")
        return Dialect("pyro", neutral=not ambiguous)


class _ImportlibView(ModuleType):
    """Only import_module is scoped. Attributes such as util and resources stay live."""

    def __init__(self, import_module):
        super().__init__(importlib.__name__, importlib.__doc__)
        self.import_module = import_module
        self.__spec__ = importlib.__spec__
        self.__package__ = importlib.__package__

    def __getattr__(self, name):
        return getattr(importlib, name)

    def __dir__(self):
        return sorted(set(vars(self)) | set(dir(importlib)))


class ScopedImports:
    """Functions capture this module's builtins, including across awaits and reloads."""

    def __init__(self, module, dialect, local_import):
        self.dialect = dialect
        self.local_import = local_import
        self.importlib = _ImportlibView(self.import_module)
        module.__pagermaid_dialect__ = dialect.name
        module.__pagermaid_neutral__ = dialect.neutral
        module.__builtins__ = {**vars(builtins), "__import__": self.import_name}

    def _translate(self, name):
        root, dot, rest = name.partition(".")
        if self.dialect.name == "modify" and root in _NAMESPACES:
            return _NAMESPACES[root] + dot + rest
        return name

    def import_module(self, name, package=None):
        absolute = resolve_name(name, package)
        if absolute == "importlib":
            return self.importlib
        translated = self._translate(absolute)
        if translated == absolute:
            local = self.local_import(absolute, (), exact=True)
            if local is not NotImplemented:
                return local
        return importlib.import_module(translated)

    def import_name(self, name, globals=None, locals=None, fromlist=(), level=0):
        absolute = name
        if level:
            package = (globals or {}).get("__package__")
            if not package:
                return builtins.__import__(name, globals, locals, fromlist, level)
            absolute = resolve_name("." * level + name, package)
        translated = self._translate(absolute)
        if translated != absolute:
            result = builtins.__import__(translated, globals, locals, fromlist, 0)
            # __import__('a.b.c') returns a. The source bound its public root, b.
            return (
                result
                if fromlist
                else sys.modules[_NAMESPACES[absolute.partition(".")[0]]]
            )
        if absolute.partition(".")[0] == "importlib":
            result = builtins.__import__(absolute, globals, locals, fromlist, 0)
            return self.importlib if result is importlib else result
        relative_root = level and not fromlist
        local = self.local_import(absolute, fromlist, exact=bool(relative_root))
        if local is not NotImplemented:
            if relative_root and "." in name:
                root = resolve_name("." * level + name.partition(".")[0], package)
                return self.local_import(root, (), exact=True)
            return local
        return builtins.__import__(name, globals, locals, fromlist, level)
