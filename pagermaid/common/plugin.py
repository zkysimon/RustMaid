"""Local plugin files, version records and remote catalogs used by apt and the web API."""

# Keep the original public signature annotations used by plugin introspection.
# ruff: noqa: UP006, UP035, UP045
import asyncio
import contextlib
import json
import math
import os
import shutil
import sys
from collections import Counter
from pathlib import Path, PureWindowsPath
from tempfile import TemporaryDirectory
from time import monotonic
from typing import Dict, List, Literal, Optional, Tuple
from urllib.parse import quote

from pydantic import (
    AliasChoices,
    BaseModel,
    Field,
    ValidationError,
    field_serializer,
    field_validator,
)

import pagermaid.modules
from pagermaid._settings import OFFICIAL_PLUGIN_SOURCES, plugin_source_dialect
from pagermaid.common import _plugin_backend
from pagermaid.common.cache import cache  # noqa: F401 - historical public import
from pagermaid.config import Config
from pagermaid.dependence import client
from pagermaid.enums import Message
from pagermaid.services import sqlite
from pagermaid.utils import logs

plugins_path = Path("plugins")
dialects_path = Path("data/plugin_dialects.json")
Dialect = Literal["pyro", "modify"]


def _valid_plugin_name(name):
    return bool(
        isinstance(name, str)
        and name
        and name not in (".", "..")
        and PureWindowsPath(name).name == name
        and ":" not in name
        and "\0" not in name
    )


def _replace_file(destination: Path, data: bytes):
    """Publish a complete file. The temporary name is invisible to plugin discovery."""
    with TemporaryDirectory(dir=destination.parent) as directory:
        staged = Path(directory, "new")
        staged.write_bytes(data)
        os.replace(staged, destination)


def _read_map(path):
    try:
        with path.open(encoding="utf-8-sig") as stream:
            mapping = json.load(stream)
    except FileNotFoundError:
        return {}
    if not isinstance(mapping, dict):
        raise TypeError(f"Expected a mapping in {path}")
    return mapping


def _json_bytes(mapping):
    return json.dumps(mapping, indent=4, ensure_ascii=False).encode("utf-8")


def _commit_files(changes):
    """Stage code and manifests on their own filesystems; undo published changes on failure."""
    with contextlib.ExitStack() as cleanup:
        staged = {}
        for path, data in changes.items():
            exists = path.exists() or path.is_symlink()
            if not exists and data is None:
                continue
            path.parent.mkdir(parents=True, exist_ok=True)
            temp = Path(cleanup.enter_context(TemporaryDirectory(dir=path.parent)))
            old = temp / "old" if exists else None
            new = temp / "new" if data is not None else None
            if old is not None:
                shutil.copy2(path, old, follow_symlinks=False)
            if new is not None:
                new.write_bytes(data)
            staged[path] = (old, new)
        published = []
        try:
            for path, (old, new) in staged.items():
                if new is None:
                    path.unlink()
                else:
                    os.replace(new, path)
                published.append((path, old))
        except BaseException:
            for path, old in reversed(published):
                if old is None:
                    path.unlink()
                else:
                    os.replace(old, path)
            raise


def _split_name(name):
    if isinstance(name, str):
        prefix, separator, bare = name.partition(":")
        if separator and prefix in OFFICIAL_PLUGIN_SOURCES:
            return prefix, bare
    return None, name


class LocalPlugin(BaseModel):
    name: str
    status: bool
    installed: bool = False
    version: Optional[float]

    @field_validator("name")
    @classmethod
    def _filename(cls, name):
        if not _valid_plugin_name(name):
            raise ValueError("Expected a plugin filename")
        return name

    @property
    def normal_path(self) -> Path:
        return plugins_path / f"{self.name}.py"

    @property
    def disabled_path(self) -> Path:
        return plugins_path / f"{self.name}.py.disabled"

    @property
    def load_status(self) -> bool:
        """插件加载状态"""
        return self.name in pagermaid.modules.plugin_list

    def remove(self):
        plugin_manager._save_install(self.name, None)

    def _rename(self, source, destination, enabled):
        try:
            source.rename(destination)
        except OSError:
            return False
        self.status = enabled
        return True

    def enable(self) -> bool:
        return self._rename(self.disabled_path, self.normal_path, True)

    def disable(self) -> bool:
        return self._rename(self.normal_path, self.disabled_path, False)


class RemotePlugin(LocalPlugin):
    section: str
    maintainer: str
    size: str
    supported: bool
    des: str = ""
    des_short: str = Field(
        default="", validation_alias=AliasChoices("des_short", "des-short")
    )
    remote_source: str
    dialect: Dialect = Field(
        default_factory=lambda data: (
            plugin_source_dialect(data["remote_source"]) or "pyro"
        )
    )
    catalog_name: str = ""

    @property
    def qualified_name(self):
        return f"{self.dialect}:{self.name}"

    @field_serializer("name")
    def _public_name(self, value):
        # Existing web clients post the displayed 'name' back to this manager.
        return self.catalog_name or value

    def remove(self):
        plugin_manager.remove_plugin(self.qualified_name)

    async def download(self) -> bytes | None:
        source = f"{self.remote_source}{quote(self.name, safe='')}"
        response = await client.get(f"{source}/main.py")
        if response.status_code == 404:
            # Older catalogs publish a single file at the catalog root.
            response = await client.get(f"{source}.py")
        if response.status_code != 200:
            return None
        return response.text.encode("utf-8")

    async def install(self) -> bool:
        return await plugin_manager._install(self)


class PluginRemote(BaseModel):
    url: str
    status: bool
    dialect: Optional[Dialect] = None

    @field_validator("url")
    @classmethod
    def _directory_url(cls, url):
        return url.rstrip("/") + "/"

    @property
    def text(self) -> str:
        return f"{'✅' if self.status else '❌'} {self.url}"


class PluginRemoteManager:
    def __init__(self):
        self.key = "plugins_remotes"

    def get_remotes(self) -> List[PluginRemote]:
        return [PluginRemote(**row) for row in sqlite.get(self.key, [])]

    def set_remotes(self, remotes: List[PluginRemote]):
        sqlite[self.key] = [remote.model_dump(exclude_none=True) for remote in remotes]

    def add_remote(self, remote_url: str, dialect: Optional[Dialect] = None) -> bool:
        remotes = self.get_remotes()
        new = PluginRemote(url=remote_url, status=True, dialect=dialect)
        if any(remote.url == new.url for remote in remotes):
            return False
        remotes.append(new)
        self.set_remotes(remotes)
        return True

    def remove_remote(self, remote_url: str) -> bool:
        remotes = self.get_remotes()
        url = remote_url.rstrip("/") + "/"
        remaining = [remote for remote in remotes if remote.url != url]
        if len(remaining) == len(remotes):
            return False
        self.set_remotes(remaining)
        return True

    def _set_status(self, url, status):
        url = url.rstrip("/") + "/"
        remotes = self.get_remotes()
        for remote in remotes:
            if remote.url == url:
                if remote.status != status:
                    remote.status = status
                    self.set_remotes(remotes)
                return True
        return False

    def disable_remote(self, remote_url: str) -> bool:
        return self._set_status(remote_url, False)

    def enable_remote(self, remote_url: str) -> bool:
        return self._set_status(remote_url, True)


class PluginManager:
    def __init__(self, remote_manager: PluginRemoteManager):
        self.remote_manager = remote_manager
        self.version_map = {}
        self.remote_version_map = {}
        self.plugins: List[LocalPlugin] = []
        self.remote_plugins: List[RemotePlugin] = []
        self._catalog_lock = asyncio.Lock()
        self._install_lock = asyncio.Lock()
        self._by_source = {}
        self._origins = {}
        self._dialects = {}
        self._legacy_dialects = {}
        self._local_hints = {}
        self._catalog_sources = ()
        self._catalog_expires = 0.0
        self.unavailable_sources = set()

    def load_local_version_map(self):
        versions = _read_map(plugins_path / "version.json")
        self.version_map.clear()
        self.version_map.update(versions)
        self._local_hints.clear()
        self._read_origins()

    def _read_origins(self):
        self._origins = _read_map(
            dialects_path.with_name("plugin_catalog_sources.json")
        )
        self._dialects = _read_map(dialects_path)
        self._legacy_dialects = _read_map(
            dialects_path.with_name("plugin_origins.json")
        )

    @staticmethod
    def _override(name):
        value = getattr(Config, "PLUGIN_DIALECTS", {}).get(name)
        return value if value in ("pyro", "modify") else None

    def _preferred_dialect(self, name):
        for choice in (
            self._override(name),
            self._dialects.get(name),
            self._legacy_dialects.get(name),
        ):
            if choice in ("pyro", "modify"):
                return choice
        return None

    def _legacy_dialect(self, name):
        """Disambiguate pre-merge version records which only stored the bare filename."""
        if name not in self.version_map or name in self._origins:
            return None
        if name not in self._local_hints:
            from pagermaid_compat.imports import PluginDialects

            module = sys.modules.get(f"plugins.{name}")
            hint = getattr(module, "__pagermaid_dialect__", None)
            if not hint or getattr(module, "__pagermaid_neutral__", False):
                hint = None
                for suffix in (".py", ".py.disabled"):
                    path = plugins_path / (name + suffix)
                    if path.is_file():
                        detected = PluginDialects(plugins_path).detect(name, path)
                        hint = (
                            detected.name if detected and not detected.neutral else None
                        )
                        break
            self._local_hints[name] = hint
        return self._local_hints[name]

    def _save_install(self, name, contents, *, dialect=None, remote=None, enabled=True):
        """Commit the plugin file, version, catalog source and loader dialect together."""
        if not _valid_plugin_name(name):
            raise ValueError("Expected a plugin filename")
        self._read_origins()  # Preserve choices edited since the last scan.
        origins = self._origins.copy()
        dialects = self._dialects.copy()
        legacy = self._legacy_dialects.copy()
        legacy_choice = legacy.pop(name, None)
        versions = _read_map(plugins_path / "version.json")
        old_versions = versions.copy()
        previous = origins.pop(name, {})
        versions.pop(name, None)
        if contents is None:
            dialects.pop(name, None)
        else:
            selected = self._override(name)
            existing = dialects.get(name) or legacy_choice
            if existing in ("pyro", "modify") and existing != previous.get("dialect"):
                # A hand-written map (including an override for a remote plugin).
                selected = selected or existing
            dialects[name] = selected or dialect
            origins[name] = {"dialect": dialect}
            if remote is not None:
                origins[name]["url"] = remote.remote_source
                versions[name] = remote.version
        changes = {
            plugins_path / f"{name}.py": contents if enabled else None,
            plugins_path / f"{name}.py.disabled": None if enabled else contents,
        }
        for path, before, after in (
            (plugins_path / "version.json", old_versions, versions),
            (
                dialects_path.with_name("plugin_catalog_sources.json"),
                self._origins,
                origins,
            ),
            (dialects_path, self._dialects, dialects),
            (
                dialects_path.with_name("plugin_origins.json"),
                self._legacy_dialects,
                legacy,
            ),
        ):
            if before != after:
                changes[path] = _json_bytes(after)
        _commit_files(changes)
        self.version_map.clear()
        self.version_map.update(versions)
        self._origins, self._dialects, self._legacy_dialects = origins, dialects, legacy
        self._local_hints.pop(name, None)
        if self._by_source:
            self._index_catalog()
        self.plugins = [p for p in self.plugins if p.name != name]
        if contents is not None:
            self.plugins.append(
                LocalPlugin(
                    name=name,
                    status=enabled,
                    installed=name in versions,
                    version=self.get_local_version(name),
                )
            )
            self.plugins.sort(key=lambda p: p.name)

    def install_attachment(self, filename, dialect):
        path = Path(filename)
        filename = path.name.removesuffix(".disabled")
        name = filename.removesuffix(".py")
        if dialect not in OFFICIAL_PLUGIN_SOURCES:
            raise ValueError("Expected a plugin dialect")
        if not filename.endswith(".py") or not _valid_plugin_name(name):
            raise ValueError("Expected a .py plugin filename")
        from pagermaid_compat.imports import PluginDialects

        detector = PluginDialects(plugins_path)
        # Classify the replacement's source independently of the old file.
        # _save_install then reapplies any explicit YAML/JSON choice.
        detector.settings.pop(name, None)
        detected = detector.detect(name, path)
        self._save_install(
            name,
            detector.source(path),
            dialect=detected.name if detected else dialect,
            enabled=filename == path.name,
        )
        if path.resolve() != (plugins_path / path.name).resolve():
            path.unlink(missing_ok=True)
        return name

    def _commit_versions(self, versions):
        data = json.dumps(versions, indent=4).encode("utf-8")
        _replace_file(plugins_path / "version.json", data)
        if versions is not self.version_map:
            self.version_map.clear()
            self.version_map.update(versions)

    def save_local_version_map(self):
        self._commit_versions(self.version_map)

    def get_local_version(self, name: str) -> Optional[float]:
        version = self.version_map.get(name)
        return float(version) if version else None

    def set_local_version(self, name: str, version: float) -> None:
        self._commit_versions({**self.version_map, name: version})

    def get_plugin_install_status(self, name: str) -> bool:
        return name in self.version_map

    @staticmethod
    def get_plugin_load_status(name: str) -> bool:
        return _valid_plugin_name(name) and (plugins_path / f"{name}.py").is_file()

    def remove_plugin(self, name: str) -> bool:
        plugin = self.get_local_plugin(name)
        if plugin is None:
            return False
        self._save_install(plugin.name, None)
        return True

    def _forget_version(self, name):
        if name in self.version_map:
            versions = self.version_map.copy()
            del versions[name]
            self._commit_versions(versions)

    def enable_plugin(self, name: str) -> bool:
        plugin = self.get_local_plugin(name)
        return plugin is not None and plugin.enable()

    def disable_plugin(self, name: str) -> bool:
        plugin = self.get_local_plugin(name)
        return plugin is not None and plugin.disable()

    def load_local_plugins(self) -> List[LocalPlugin]:
        self.load_local_version_map()
        names = set()
        for entry in plugins_path.iterdir():
            filename = entry.name.removesuffix(".disabled")
            if filename.endswith(".py") and entry.is_file():
                name = filename.removesuffix(".py")
                if _valid_plugin_name(name):
                    names.add(name)
        self.plugins = [
            LocalPlugin(
                name=name,
                installed=self.get_plugin_install_status(name),
                status=self.get_plugin_load_status(name),
                version=self.get_local_version(name),
            )
            for name in sorted(names)
        ]
        return self.plugins

    def get_local_plugin(self, name: str) -> LocalPlugin:
        dialect, bare = _split_name(name)
        if not _valid_plugin_name(bare):
            return None
        if dialect:
            if dialect != self.installed_dialect(bare):
                return None
            candidate = self.get_remote_plugin(name)
            installed_url = self._origins.get(bare, {}).get("url")
            if installed_url and candidate and candidate.remote_source != installed_url:
                return None
        return next((plugin for plugin in self.plugins if plugin.name == bare), None)

    @staticmethod
    async def fetch_remote_url(url: str) -> List[Dict]:
        try:
            response = await client.get(f"{url}list.json")
            response.raise_for_status()
            entries = response.json()["list"]
            if not isinstance(entries, list):
                raise TypeError("Expected a plugin list")
            return entries
        except Exception as exc:
            logs.error(f"获取远程插件列表失败: {exc}")
            raise

    def catalog_sources(self):
        primary = Config.GIT_SOURCE.rstrip("/") + "/"
        configured = getattr(Config, "PLUGIN_SOURCES", OFFICIAL_PLUGIN_SOURCES)
        mirrors = {
            url.rstrip("/") + "/": dialect
            for dialect, url in configured.items()
            if dialect in OFFICIAL_PLUGIN_SOURCES and url
        }
        # Honor an explicitly configured mirror even if git_source is still the shipped default.
        primary_kind = plugin_source_dialect(primary)
        if primary_kind and primary == OFFICIAL_PLUGIN_SOURCES[primary_kind]:
            primary = configured.get(primary_kind, primary).rstrip("/") + "/"
        default_dialect = (
            mirrors.get(primary)
            or plugin_source_dialect(primary)
            or getattr(Config, "PLUGIN_DEFAULT_DIALECT", "pyro")
        )
        sources = {primary: default_dialect}
        if migrated := getattr(Config, "PLUGIN_MIGRATED_SOURCE", None):
            sources[migrated.rstrip("/") + "/"] = (
                plugin_source_dialect(migrated) or default_dialect
            )
        sources.update(mirrors)
        for remote in self.remote_manager.get_remotes():
            url = remote.url.rstrip("/") + "/"
            sources.setdefault(
                url, remote.dialect or plugin_source_dialect(url) or default_dialect
            )
        return tuple(sources.items())

    def _index_catalog(self):
        catalog = {}
        for (source, name), plugin in self._by_source.items():
            # Same-dialect mirrors use the first source unless another is already installed.
            if self._origins.get(name, {}).get("url") == source:
                catalog[plugin.dialect, name] = plugin
            else:
                catalog.setdefault((plugin.dialect, name), plugin)
        self.remote_plugins[:] = catalog.values()
        counts = Counter(p.name for p in self.remote_plugins)
        for plugin in self.remote_plugins:
            qualify = (
                counts[plugin.name] > 1
                or self.get_remote_plugin(plugin.name) is not plugin
            )
            plugin.catalog_name = plugin.qualified_name if qualify else plugin.name
        self.remote_version_map = {
            p.catalog_name: p.version for p in self.remote_plugins
        }
        for name in counts:
            if name not in self.remote_version_map and (
                plugin := self.get_remote_plugin(name)
            ):
                self.remote_version_map[name] = plugin.version

    async def _load_catalog(self, use_cache):
        async with self._catalog_lock:
            sources = self.catalog_sources()
            self._read_origins()
            if (
                use_cache
                and self._catalog_sources == sources
                and monotonic() < self._catalog_expires
            ):
                self._index_catalog()
                return self.remote_plugins

            by_source = {}
            unavailable = set()
            for source, dialect in sources:
                try:
                    rows = await self.fetch_remote_url(source)
                except Exception:  # noqa: BLE001 - isolate each catalog source
                    unavailable.add(source)
                    self.remote_manager.disable_remote(source)
                    continue
                self.remote_manager.enable_remote(source)
                for row in rows:
                    try:
                        plugin = RemotePlugin(
                            **{
                                **row,
                                "status": False,
                                "remote_source": source,
                                "dialect": dialect,
                                "catalog_name": "",
                            }
                        )
                    except (TypeError, ValidationError):
                        logs.warning(f"远程插件 {row} 信息不完整")
                        continue
                    by_source.setdefault((source, plugin.name), plugin)

            self._by_source = by_source
            self.unavailable_sources = unavailable
            self._catalog_sources = sources
            self._catalog_expires = monotonic() + 15 * 60
            self._index_catalog()
            return self.remote_plugins

    async def load_remote_plugins_no_cache(self) -> List[RemotePlugin]:
        return await self._load_catalog(use_cache=False)

    async def load_remote_plugins_cache(self) -> List[RemotePlugin]:
        return await self._load_catalog(use_cache=True)

    async def load_remote_plugins(
        self, enable_cache: bool = True
    ) -> List[RemotePlugin]:
        if enable_cache:
            plugins = await self.load_remote_plugins_cache()
        else:
            plugins = await self.load_remote_plugins_no_cache()
        for plugin in plugins:
            selected = self.is_installed_source(plugin)
            plugin.status = selected and self.get_plugin_load_status(plugin.name)
            plugin.installed = plugin.status or (
                selected and plugin.disabled_path.is_file()
            )
        return plugins

    def installed_dialect(self, name):
        origin = self._origins.get(name, {})
        if origin.get("url"):
            return origin["dialect"]
        if plugin := self.get_remote_plugin(name):
            return plugin.dialect
        return (
            self._preferred_dialect(name)
            or self._legacy_dialect(name)
            or self.catalog_sources()[0][1]
        )

    def is_installed_source(self, plugin):
        origin = self._origins.get(plugin.name)
        if origin and origin.get("url"):
            return origin["url"] == plugin.remote_source
        return self.get_remote_plugin(plugin.name) is plugin

    def get_remote_plugin(self, name: str) -> RemotePlugin:
        dialect, bare = _split_name(name)
        if not _valid_plugin_name(bare):
            return None
        candidates = [p for p in self.remote_plugins if p.name == bare]
        if dialect:
            return next((p for p in candidates if p.dialect == dialect), None)
        installed_url = self._origins.get(bare, {}).get("url")
        if installed_url:
            # Never switch repositories on an update just because one feed is down.
            return self._by_source.get((installed_url, bare))
        override = self._preferred_dialect(bare)
        legacy = self._legacy_dialect(bare) if not override else None
        if preferred := override or legacy:
            for plugin in candidates:
                if plugin.dialect == preferred:
                    return plugin
            if legacy:
                # An old file identifies the other SDK. Wait for its feed or an explicit install.
                return None
        return next(iter(candidates), None)

    def plugin_need_update(self, name: str) -> bool:
        plugin = self.get_remote_plugin(name)
        return plugin is not None and self._can_update(plugin)

    def _can_update(self, plugin):
        local = self.get_local_version(plugin.name)
        return (
            self.is_installed_source(plugin)
            and local is not None
            and not math.isclose(local, 0.0)
            and bool(plugin.version)
            and local < plugin.version
        )

    async def _install(self, plugin, *, update=False):
        async with self._install_lock:
            if update and not self._can_update(plugin):
                return False
            contents = await plugin.download()
            if contents is None:
                return False
            if update and not self._can_update(plugin):
                # A simultaneous uninstall or pin wins over the pending download.
                return False
            self._save_install(
                plugin.name, contents, dialect=plugin.dialect, remote=plugin
            )
            return True

    async def install_remote_plugin(self, name: str) -> bool:
        plugin = self.get_remote_plugin(name)
        return plugin is not None and await self._install(plugin)

    async def update_remote_plugin(self, name: str) -> bool:
        plugin = self.get_remote_plugin(name)
        return plugin is not None and await self._install(plugin, update=True)

    async def update_all_remote_plugin(self) -> List[RemotePlugin]:
        updated = []
        for name in tuple(self.version_map):
            plugin = self.get_remote_plugin(name)
            if plugin is not None and await self._install(plugin, update=True):
                updated.append(plugin)
        return updated

    @staticmethod
    async def download_from_message(message: Message) -> str:
        return await _plugin_backend.download_from_message(message)

    def get_plugins_status(
        self,
    ) -> Tuple[List[str], List[LocalPlugin], List[LocalPlugin]]:
        active = pagermaid.modules.plugin_list
        failed = [p for p in self.plugins if p.status and not p.load_status]
        disabled = [p for p in self.plugins if not p.status]
        return active, failed, disabled


plugin_remote_manager = PluginRemoteManager()
plugin_manager = PluginManager(plugin_remote_manager)
