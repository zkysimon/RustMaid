"""Fresh-process callbacks for the interrupted database restore regression."""

import os
import sys
from contextlib import closing
from importlib import import_module
from pathlib import Path
from types import ModuleType
from unittest.mock import patch


def offline(event, args):
    if event in {
        "socket.connect",
        "socket.getaddrinfo",
        "subprocess.Popen",
        "os.system",
    }:
        raise AssertionError(f"Unexpected external I/O during recovery: {event}")
    if event == "sqlite3.connect":
        path = Path(os.fsdecode(args[0]))
        database = Path("data/data.sqlite")
        if path in (database, database.absolute()):
            assert not Path(".pagermaid-recovery.pending").exists(), (
                "Store opened before replay finished"
            )


def interrupt(product):
    # Install the fault before the package initializer attempts startup recovery.
    package = ModuleType("pagermaid")
    package.__path__ = [str(product / "pagermaid")]
    sys.modules["pagermaid"] = package
    from pagermaid.common import _backup_archive

    replace = _backup_archive._durable_replace

    def publish_and_stop(source, target):
        replace(source, target)
        if target.name == "catalog.txt":
            os._exit(73)

    with patch.object(_backup_archive, "_durable_replace", publish_and_stop):
        import_module("pagermaid.update")
    raise AssertionError("Startup did not publish the fixture catalog")


def restart(product):
    # This process takes the normal startup path, including config migration and
    # the production SqliteDict worker opening the restored historical schema.
    import pagermaid
    from pagermaid.config import config
    from pagermaid.dependence import sqlite

    with closing(sqlite):
        assert Path(pagermaid.__file__).resolve().parents[1] == product
        assert config["fixture_setting"] == "restored"
        assert sqlite["sample.preferences"] == {"theme": "blue"}
        sqlite["sample.preferences"] = {"theme": "green"}
        assert sqlite["sample.preferences"] == {"theme": "green"}


if __name__ == "__main__":
    root = Path(sys.argv[1]).resolve()
    sys.path.insert(0, str(root))
    sys.addaudithook(offline)
    {"interrupt": interrupt, "restart": restart}[sys.argv[2]](root)
