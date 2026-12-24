# Python plugin benchmarks

Run these harnesses against a paired RustMaid application and Python worker in a disposable instance. They do not need a live Telegram account. See each script's `--help` for the binary, Python environment, and plugin fixture arguments.

- `managed-sdk-reload.py`, `global-reload.py`, `reload-corpus.py`: complete reload and stored data/handler checks.
- `plugin-unload.py`, `plugin-unload-fallback.py`: plugin unload and fallback costs.
- `plugin-reconcile.py`: package reconciliation.

The historical component versus mixed-runtime replay benchmark is no longer applicable to the Python-only extension system. Its old measurements are not predictions for these plugins.
