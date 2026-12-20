"""Load one plugin generation with module-local imports for its two dialects."""

import ast
import importlib
import sys
from contextlib import contextmanager
from contextvars import ContextVar
from functools import partial
from importlib.machinery import PathFinder, SourceFileLoader
from importlib.util import find_spec, spec_from_file_location, spec_from_loader
from itertools import count
from pathlib import Path
from types import ModuleType

from pagermaid_compat.imports import Dialect, PluginDialects, ScopedImports
from pagermaid_compat.attribution import plugin_section
from pagermaid_compat.health import runtime as _health

# Pyro's pyromod installs the legacy EmojiStatus binding adjustment here.
after_plugin_import = None

_active = ContextVar("pagermaid_plugin_imports", default=None)
_generations = count()


class _ActiveFinder:
    """Dormant for ordinary Python imports, including imports in other threads."""

    def find_spec(self, fullname, path=None, target=None):
        activation = _active.get()
        if activation is not None and activation.generation is not None:
            return activation.generation.find_spec(fullname, path)
        return None


_finder = _ActiveFinder()


class _DuringImport:
    def __init__(self, generation):
        self.generation = generation

    def __enter__(self):
        self.token = _active.set(self)

    def __exit__(self, *exc):
        # A task created by plugin top-level code can inherit this ContextVar.
        # Its copy must stop participating when the synchronous import finishes.
        self.generation = None
        _active.reset(self.token)


class _Alias:
    def __init__(self, target):
        self.target = target

    def create_module(self, spec):
        return None

    def exec_module(self, module):
        sys.modules[module.__spec__.name] = self.target()


class _Source(SourceFileLoader):
    def __init__(self, generation, name, public, path, dialect):
        super().__init__(name, str(path))
        self.generation = generation
        self.public = public
        self.dialect = dialect

    def create_module(self, spec):
        previous = self.generation.previous.pop(spec.name, None)
        if previous is None:
            return None
        if (
            self.dialect is not None
            and self.dialect.name != _module_dialect(previous).name
        ):
            # Old callback globals (including previously imported functions) must
            # still belong to their original dialect when this file changes sides.
            return None
        # A reused package must resolve its children again. A retired package
        # keeps those attributes for old callbacks still using its globals.
        for attr, value in tuple(vars(previous).items()):
            if (
                isinstance(value, ModuleType)
                and self.generation.previous.get(f"{spec.name}.{attr}") is value
            ):
                delattr(previous, attr)
        previous.__loader__ = self
        previous.__file__ = spec.origin
        previous.__cached__ = spec.cached
        if spec.submodule_search_locations is None:
            vars(previous).pop("__path__", None)
        else:
            previous.__path__ = spec.submodule_search_locations
        return previous

    def get_code(self, fullname):
        # Never trust timestamp pycs across same-size edits within a second.
        source = self.generation.dialects.source(Path(self.path))
        if self.name != self.public:
            # A second helper instance keeps its public __name__. Class decorators
            # (e.g. dataclass) resolve string annotations via sys.modules[cls.__module__]
            # and need this instance's actual, independent import key.
            tree = ast.parse(source, self.path)
            for node in ast.walk(tree):
                if isinstance(node, ast.ClassDef):
                    position = int(ast.get_docstring(node, clean=False) is not None)
                    binding = ast.Assign(
                        [ast.Name("__module__", ast.Store())], ast.Constant(self.name)
                    )
                    node.body.insert(position, ast.copy_location(binding, node))
            source = ast.fix_missing_locations(tree)
        return self.source_to_code(source, self.path)

    def exec_module(self, module):
        module.__name__ = self.public
        module.__package__ = (
            self.public
            if hasattr(module, "__path__")
            else self.public.rpartition(".")[0]
        )
        alias = None
        if self.dialect is not None:
            self.generation.scope(module, self.public, self.dialect)
            if self.name == self.public:
                alias = self.generation.bare_alias(self.public)
        if alias:
            sys.modules[alias] = module
        try:
            owner = self.public.split(".", 2)[1] if self.public.startswith("plugins.") else ""
            if owner and _health.blocked(owner, self.path):
                raise ImportError(f"Plugin {owner!r} is isolated after an event-loop stall; see the health log")
            with plugin_section(owner):
                code = self.get_code(self.name)
                exec(code, vars(module))  # noqa: S102 - selected source, in its own module globals
                if self.dialect and self.dialect.name == "pyro" and after_plugin_import:
                    after_plugin_import(module, code)
        except BaseException as exc:
            if self.generation.failures is not None:
                self.generation.failures[self.name] = exc
            if self.dialect:
                self.generation.loaded.pop((self.public, self.dialect.name), None)
            if alias and sys.modules.get(alias) is module:
                del sys.modules[alias]
            _unlink_parent(self.name, module)
            raise


class _Directory:
    """A plugin namespace package (a helper directory with no __init__.py)."""

    def __init__(self, generation, public, dialect):
        self.generation = generation
        self.public = public
        self.dialect = dialect

    def create_module(self, spec):
        return None

    def exec_module(self, module):
        module.__name__ = module.__package__ = self.public
        module.__file__ = None
        if self.dialect:
            self.generation.scope(module, self.public, self.dialect)
            if module.__spec__.name == self.public:
                alias = self.generation.bare_alias(self.public)
                if alias:
                    sys.modules[alias] = module


class _PluginsView(ModuleType):
    """Resolve attributes of 'import plugins' in the caller's own helper namespace."""

    def __init__(self, package, roots, load):
        super().__init__(package.__name__, package.__doc__)
        self.__package__ = package.__package__
        self.__spec__ = package.__spec__
        self._package = package
        self._roots = roots
        self._load = load

    def __getattr__(self, name):
        if name in self._roots:
            return self._load("plugins." + name)
        return getattr(self._package, name)


def _module_dialect(module):
    # The import machinery publishes the module before exec_module sets markers.
    loader = vars(module).get("__loader__")
    if isinstance(loader, (_Source, _Directory)) and loader.dialect:
        return loader.dialect
    return Dialect(
        vars(module).get("__pagermaid_dialect__", "pyro"),
        vars(module).get("__pagermaid_neutral__", False),
    )


def _source_file(directory, name):
    # Python prefers a regular package over a sibling module over a namespace.
    root = directory / name
    package = root / "__init__.py"
    if package.is_file():
        return package
    module = directory / (name + ".py")
    if module.is_file() or not root.is_dir():
        return module
    return root


def _same_origin(origin, path):
    return bool(origin) and Path(origin).resolve() == path.resolve()


def _same_package(origin, search_paths, path):
    return _same_origin(origin, path) or (
        path.is_dir() and any(_same_origin(p, path) for p in search_paths or ())
    )


def _unlink_parent(name, module):
    parent_name, _, attr = name.rpartition(".")
    parent = sys.modules.get(parent_name)
    if parent is not None and vars(parent).get(attr) is module:
        delattr(parent, attr)


def _forget(name):
    module = sys.modules.pop(name, None)
    if module is not None:
        _unlink_parent(name, module)
    return module


class _Imports:
    def __init__(self, directory, builtins, plugins, previous):
        self.directory = directory
        self.plugins = set(plugins)
        self.retired = False
        self.builtins = builtins
        self.previous = previous
        config = getattr(sys.modules.get("pagermaid.config"), "Config", None)
        self.dialects = PluginDialects(
            directory, getattr(config, "PLUGIN_DIALECTS", None)
        )
        self.failures = {}
        self.loaded = {}
        self.views = {}
        # A helper used by both dialects needs two sets of globals. Only the
        # second instance needs a private import cache key (and import lock).
        self.private_prefix = f"pagermaid_compat._helpers_{next(_generations)}_"
        self.roots = {}
        for path in directory.iterdir():
            if path.is_file() and path.suffix == ".py" and path.stem != "__init__":
                name = path.stem
            elif path.is_dir() and path.name != "__pycache__":
                name = path.name
            else:
                continue
            self.roots[name] = _source_file(directory, name)

        self.bare = set()
        self.public_aliases = set()
        self.preloaded = {}
        for name, path in self.roots.items():
            if (
                name
                in {"pagermaid", "pyromod", "pagermaid_compat", "plugins", "importlib"}
                or "." in name
            ):
                continue
            module = sys.modules.get(name)
            if module is None and name in sys.modules:
                continue
            if module is not None:
                if not _same_package(
                    getattr(module, "__file__", None),
                    getattr(module, "__path__", ()),
                    path,
                ):
                    continue
                self.preloaded["plugins." + name] = module
                self.public_aliases.add(name)
            else:
                spec = find_spec(name)
                if spec is not None:
                    if not _same_package(
                        spec.origin, spec.submodule_search_locations, path
                    ):
                        continue
                    self.public_aliases.add(name)
                    qualified = sys.modules.get("plugins." + name)
                    if qualified is not None:
                        sys.modules[name] = qualified
            # A plugin can also import its siblings when plugins/ is off sys.path.
            self.bare.add(name)

        self.primary = self.dialects.helper_owners(self.plugins, self.roots, self.bare)
        self.claim_modify_preimports()

    def claim_modify_preimports(self):
        # An ordinary import before startup used canonical Pyro globals. Keep
        # that object valid for its caller, then load a Modify entrypoint in its
        # own namespace. Reusing a Pyro preimport needs no second execution.
        for root in self.plugins:
            public = "plugins." + root
            preloaded = sys.modules.get(public) or self.preloaded.get(public)
            if (
                preloaded is None
                or root not in self.roots
                or "__pagermaid_dialect__" in vars(preloaded)
            ):
                continue
            path = self.roots[root]
            choice = (
                self.primary.get(root)
                or self.dialects.detect(root, path)
                or self.dialects.default()
            )
            if choice.name != "modify":
                continue
            self.preloaded.pop(public, None)
            for name in (root, public):
                module = sys.modules.get(name)
                if module is not None and _same_package(
                    getattr(module, "__file__", None),
                    getattr(module, "__path__", ()),
                    path,
                ):
                    _forget(name)
                    for child in tuple(sys.modules):
                        if child.startswith(name + "."):
                            sys.modules.pop(child, None)

    def bare_alias(self, public):
        short = public.removeprefix("plugins.")
        return short if short.partition(".")[0] in self.public_aliases else None

    def scope(self, module, public, dialect):
        owner = public.split(".")[1]
        ScopedImports(
            module,
            dialect,
            partial(self.local_import, owner, module.__package__, dialect),
        )
        self.loaded[public, dialect.name] = module

    def plugin_path(self, public):
        parts = public.split(".")[1:]
        if not parts or parts[0] not in self.roots:
            return None
        if len(parts) == 1:
            return self.roots[parts[0]]
        if any(not part or Path(part).name != part for part in parts):
            return None
        directory = self.directory.joinpath(*parts[:-1])
        file = _source_file(directory, parts[-1])
        return file if file.exists() else None

    def find_spec(self, fullname, search_path):
        if self.retired and not fullname.startswith(self.private_prefix):
            return None
        if self.failures and fullname in self.failures:
            raise self.failures[fullname]
        if fullname in self.preloaded:
            return spec_from_loader(fullname, _Alias(lambda: self.preloaded[fullname]))
        if fullname.partition(".")[0] in self.public_aliases:
            return spec_from_loader(
                fullname, _Alias(lambda: importlib.import_module("plugins." + fullname))
            )
        if fullname in self.builtins:
            file = self.builtins[fullname]
            return spec_from_file_location(
                fullname, file, loader=_Source(self, fullname, fullname, file, None)
            )
        if fullname == "plugins":
            init = self.directory / "__init__.py"
            if init.is_file():
                return spec_from_file_location(fullname, init)
            spec = spec_from_loader(fullname, loader=None, is_package=True)
            spec.submodule_search_locations.append(str(self.directory))
            return spec
        forced = None
        if fullname.startswith("plugins."):
            public = fullname
        elif fullname.startswith(self.private_prefix):
            forced, dot, tail = fullname.removeprefix(self.private_prefix).partition(
                "."
            )
            if forced not in {"pyro", "modify"}:
                return None
            if not dot:
                return self.directory_spec(fullname, fullname, None, None)
            public = "plugins." + tail
        else:
            return None
        root = public.split(".")[1]
        if root not in self.roots:
            return None
        file = self.plugin_path(public)
        if file is None:
            # A plugin package can extend __path__ to find bundled helpers.
            spec = PathFinder.find_spec(fullname, search_path) if search_path else None
            if spec is None or not isinstance(spec.loader, SourceFileLoader):
                return None
            file = Path(spec.origin)
        if forced:
            dialect = Dialect(forced)
            old = self.loaded.get((public, forced))
            if old is not None:
                return spec_from_loader(
                    fullname, _Alias(lambda: old), is_package=hasattr(old, "__path__")
                )
        else:
            dialect = self.primary.get(root)
            if dialect is None:
                dialect = (
                    self.dialects.detect(root, self.roots[root])
                    or self.dialects.default()
                )
                self.primary[root] = dialect
        if file.is_dir():
            return self.directory_spec(fullname, public, file, dialect)
        loader = _Source(self, fullname, public, file, dialect)
        return spec_from_file_location(fullname, file, loader=loader)

    def directory_spec(self, fullname, public, directory, dialect):
        spec = spec_from_loader(
            fullname, _Directory(self, public, dialect), is_package=True
        )
        if directory is not None:
            spec.submodule_search_locations.append(str(directory))
        return spec

    def _load(self, owner, caller, public, *, optional=False):
        # Independent plugins keep their own dialect. Unmarked dependencies
        # inherit their importing plugin's dialect, including deferred imports.
        root = public.split(".")[1]
        dialect = caller
        if root != owner:
            choose = (
                self.dialects.detect
                if root in self.plugins
                else self.dialects.provenance
            )
            dialect = choose(root, self.roots[root]) or caller
        cached = self.loaded.get((public, dialect.name))
        if cached is not None and self.retired:
            # A suspended callback belongs to a package retired by a reload.
            return cached
        main = sys.modules.get("plugins." + root) or self.preloaded.get(
            "plugins." + root
        )
        primary = (
            _module_dialect(main)
            if main is not None
            else self.primary.setdefault(root, dialect)
        )
        if not self.retired and primary.name == dialect.name:
            actual = public
        else:
            actual = self.private_prefix + dialect.name + public.removeprefix("plugins")
        with _DuringImport(self):
            try:
                return importlib.import_module(actual)
            except ModuleNotFoundError as error:
                # A from-list item may be a plain attribute. Ignore only a missing
                # requested child, never an exception from the child's dependency.
                if (
                    optional
                    and error.name == actual
                    and sys.modules.get(actual, True) is not None
                ):
                    return None
                raise

    def local_import(self, owner, package, dialect, name, fromlist, *, exact):
        root, dot, tail = name.partition(".")
        if root == "plugins":
            if tail and tail.partition(".")[0] not in self.roots:
                return NotImplemented
            public = name
        elif root in self.bare:
            bare_root = "plugins." + root
            public = bare_root + dot + tail
        elif package != "plugins" and root not in sys.modules:
            # Some archived helper packages used bare sibling names. Avoid
            # shadowing a normally importable module or changing sys.path.
            bare_root = package + "." + root
            file = self.plugin_path(bare_root)
            if file is None or find_spec(root) is not None:
                return NotImplemented
            public = bare_root + dot + tail
        else:
            return NotImplemented
        load = partial(self._load, owner, dialect)
        with _DuringImport(self):
            if public == "plugins" or (
                root == "plugins" and not exact and not fromlist
            ):
                key = (owner, dialect)
                if key not in self.views:
                    package = importlib.import_module("plugins")
                    self.views[key] = _PluginsView(package, self.roots, load)
                view = self.views[key]
                if public == "plugins":
                    for item in fromlist or ():
                        if item in self.roots:
                            load("plugins." + item)
                    return view
            module = load(public)
            if exact:
                return module
            if fromlist:
                if hasattr(module, "__path__"):
                    self.load_fromlist(load, public, module, fromlist)
                return module
            if root == "plugins":
                return view
            return load(bare_root)

    def load_fromlist(self, load, public, module, fromlist):
        for item in fromlist:
            if item == "*":
                items = (name for name in getattr(module, "__all__", ()) if name != "*")
                self.load_fromlist(load, public, module, items)
            elif not hasattr(module, item):
                imported = load(f"{public}.{item}", optional=True)
                if imported is not None and item not in vars(module):
                    # A circular from-import may return a child still executing.
                    # IMPORT_FROM's sys.modules fallback only knows its public name.
                    setattr(module, item, imported)


@contextmanager
def local_imports(modules, previous_modules=(), previous_plugins=(), *, reload=False):
    """Use Python's import locks/cache for startup, callbacks, helpers and reload."""
    importlib.invalidate_caches()
    directory = Path("plugins").resolve()
    modules_dir = Path(modules.__file__).parent
    builtins = {
        f"pagermaid.modules.{name}": _source_file(modules_dir, name)
        for name in modules.module_list
    }
    previous = {}
    if reload:
        names = set(builtins)
        names.update(f"pagermaid.modules.{name}" for name in previous_modules)
        for plugin in set(previous_plugins) | set(modules.plugin_list):
            qualified = "plugins." + plugin
            names.add(qualified)
            bare = sys.modules.get(plugin)
            if bare is not None and (
                bare is sys.modules.get(qualified)
                or _same_origin(
                    getattr(bare, "__file__", None), _source_file(directory, plugin)
                )
            ):
                names.add(plugin)
                previous[qualified] = bare
        # Helpers can be packages, bare aliases or first imported inside callbacks.
        for name, module in tuple(sys.modules.items()):
            loader = (
                vars(module).get("__loader__")
                if isinstance(module, ModuleType)
                else None
            )
            if (
                isinstance(loader, (_Source, _Directory))
                and loader.generation.directory == directory
            ):
                loader.generation.retired = True
                names.add(name)
        # Detach parents before children so retiring a package doesn't erase
        # the child globals of callbacks that still belong to an older dialect.
        for name in sorted(names, key=lambda item: item.count(".")):
            old = _forget(name)
            if old is not None:
                previous[name] = old

    generation = _Imports(directory, builtins, modules.plugin_list, previous)
    if _finder not in sys.meta_path:
        sys.meta_path.insert(0, _finder)
    try:
        with _DuringImport(generation):
            yield
    finally:
        previous.clear()
        generation.failures = None
