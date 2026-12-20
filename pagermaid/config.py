import os
import sys
from json import load as load_json
from pathlib import Path
from shutil import copyfile
from tempfile import NamedTemporaryFile as _TemporaryFile
from typing import Dict  # noqa: UP035 - public v1.5.14 annotation

from yaml import FullLoader, YAMLError, load, safe_load

from ._legacy_config import ConfigModule as _LegacyConfigModule
from ._settings import Config, _resolve
from ._settings import strtobool as strtobool  # noqa: PLC0414 - public re-export
from .version import pgm_pyrogram as _pyro

DATA_PATH = Path("data")
CONFIG_PATH = DATA_PATH / "config.yml"


def _read_config():
    DATA_PATH.mkdir(exist_ok=True)
    try:
        with CONFIG_PATH.open(encoding="utf-8") as stream:
            return load(stream, Loader=FullLoader)
    except FileNotFoundError:
        print(
            "The configuration file does not exist, and a new configuration file is being generated."
        )
        with _TemporaryFile(dir=DATA_PATH, delete=False) as pending:
            temp = Path(pending.name)
        try:
            copyfile("config.gen.yml", temp)
            if not CONFIG_PATH.exists():
                temp.replace(CONFIG_PATH)
        finally:
            temp.unlink(missing_ok=True)
        sys.exit(1)


def _read_catalog(language):
    path = Path(f"languages/built-in/{language}.yml")
    with path.open(encoding="utf-8") as stream:
        catalog = safe_load(stream)
    if not isinstance(catalog, dict):
        raise TypeError(f"Expected a translation mapping in {path}")
    return catalog


def _catalogs(language):
    try:
        english = _read_catalog("en")
    except (OSError, TypeError, ValueError, YAMLError) as exc:
        print("[Error] Reading English language YAML file failed.")
        print(exc)
        sys.exit(1)
    if language == "en":
        return english, english.copy()
    try:
        return english, _read_catalog(language)
    except (OSError, TypeError, ValueError, YAMLError) as exc:
        print("[Degrade] Reading language YAML file failed, try to use the english language file.")
        print(exc)
        return english, english.copy()


def _read_aliases():
    try:
        with (DATA_PATH / "alias.json").open(encoding="utf-8") as stream:
            aliases = load_json(stream)
    except (OSError, ValueError):
        return {}
    return aliases if isinstance(aliases, dict) else {}


config: Dict = _read_config()  # noqa: UP006
try:
    _values = _resolve(config, os.environ, pyro=_pyro)
except ValueError as _error:
    print(_error)
    sys.exit(1)
_values["lang_default_dict"], _values["lang_dict"] = _catalogs(_values["LANGUAGE"])
_values["alias_dict"] = _read_aliases()
for _name, _value in _values.items():
    setattr(Config, _name, _value)

# Keep the package attribute, sys.modules entry and reload target the very same module.
sys.modules[__name__].__class__ = _LegacyConfigModule
