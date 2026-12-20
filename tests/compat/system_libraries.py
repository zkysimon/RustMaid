"""Resolve the one platform library that Telethon discovers during SDK import."""

import sys
from contextlib import nullcontext
from unittest.mock import patch


def native_library_fixture(backend):
    if backend != "modify" or not sys.platform.startswith("linux"):
        return nullcontext()

    from ctypes import util

    # Linux can invoke ldconfig for this lookup. Cache the actual local answer
    # before the offline guard is installed. Other lookups remain subject to it.
    find_library = util.find_library
    ssl = find_library("ssl")

    def cached_lookup(name):
        return ssl if name == "ssl" else find_library(name)

    return patch.object(util, "find_library", cached_lookup)
