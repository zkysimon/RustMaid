"""
pyromod - A monkeypatcher add-on for Pyrogram
Copyright (C) 2020 Cezar H. <https://github.com/usernein>

This file is part of pyromod.

pyromod is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License, or
(at your option) any later version.

pyromod is distributed in the hope that it will be useful,
but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
GNU General Public License for more details.

You should have received a copy of the GNU General Public License
along with pyromod.  If not, see <https://www.gnu.org/licenses/>.
"""


def patch(obj):
    """Install marked methods on the native class and retain its original methods."""

    def wrapper(container):
        for name, method in vars(container).items():
            if not getattr(method, "patchable", False):
                continue
            previous = getattr(obj, name, None)
            # Reloading must not point old__init__ at the patch itself. Plugin
            # callables such as functools.partial may not have a qualified name.
            original_name = f"old{name}"
            qualified_name = getattr(method, "__qualname__", None)
            reinstall = previous is method or (
                qualified_name is not None
                and getattr(previous, "__qualname__", None) == qualified_name
                and getattr(previous, "__module__", None)
                == getattr(method, "__module__", None)
            )
            if not reinstall or not hasattr(obj, original_name):
                setattr(obj, original_name, previous)
            setattr(obj, name, method)
        return container

    return wrapper


def patchable(func):
    func.patchable = True
    return func
