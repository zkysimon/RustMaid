"""Expose the historical YAML dictionary on the modern, reloadable config module."""

from collections.abc import MutableMapping
from types import ModuleType


class ConfigModule(ModuleType):
    # Module equality, hashing, repr, __spec__ and all normal attributes stay native.
    def __getitem__(self, key):
        return self.config[key]

    def __setitem__(self, key, value):
        self.config[key] = value

    def __delitem__(self, key):
        del self.config[key]

    def __contains__(self, key):
        return key in self.config

    def __iter__(self):
        return iter(self.config)

    def __reversed__(self):
        return reversed(self.config)

    def __len__(self):
        return len(self.config)

    def __getattr__(self, name):
        if name in _DICT_METHODS:
            return getattr(self.config, name)
        raise AttributeError(f"module {self.__name__!r} has no attribute {name!r}")

    def __dir__(self):
        return sorted(set(super().__dir__()) | _DICT_METHODS)

    def __or__(self, other):
        return self.config | other

    def __ror__(self, other):
        return other | self.config

    def __ior__(self, other):
        self.config.update(other)
        return self


_DICT_METHODS = {name for name in vars(dict) if not name.startswith("_")}
MutableMapping.register(ConfigModule)
