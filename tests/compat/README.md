# PagerMaid compatibility probe

This directory contains historical controls and pinned archive fixtures. For the current **single application**, run [the unified suite](../run.py), [the mixed catalog audit](../unified/catalog/README.md) or [the API surface check](../unified/surface.md). The separate-runtime measurements below are reference observations.

Run from the workspace root with a Python environment containing the selected backend’s release dependencies, including its Telegram SDK fork. The reference and candidate must both be standalone deployment trees. The v1.5.14 baselines used here are Pyro commit `35fff9bd` and Modify commit `96b7e623`.

```sh
python tests/compat/compare.py --backend pyro --reference /path/to/PagerMaid-Pyro --candidate /path/to/pyro-control
python tests/compat/compare.py --backend modify --reference /path/to/PagerMaid-Modify --candidate /path/to/modify-control
```

Pass both paths explicitly when comparing legacy control trees. Use `--python /path/to/venv/python` to select the worker interpreter. Passing the reference as both paths checks reproducibility.

Each worker copies the runtime packages, built-in languages and config template into a fresh temporary directory. It supplies generated local credentials, an empty session directory, a command alias, and the example plugin. It loads all 15 built-ins through PagerMaid’s normal loader. Sentry initialization and its Git revision lookup use fixtures. The HTTP client calls the FastAPI app directly over ASGI.

The comparison covers the following contracts.

- Built-in commands, subcommands, decorator options, help text and permissions. Each registered SDK handler is checked in dispatch order, with native filters exercised on synthetic messages.
- A baseline-derived Python API catalog scans every reference module under `pagermaid` and `pyromod` except the active `__main__` runner. It resolves the old import paths, including callable aliases and package reexports, in each worker. It compares constructor parameters and defaults, inherited first-party members, method binding, async and generator behavior, and property accessors. Output identifies unresolved baseline names and signature changes by qualified name. Additional candidate symbols are accepted.
- Curated plugin imports and calling signatures, including the methods added to native SDK classes. The example plugin exercises typed injection, hooks, aliases, group and private filters, edits, direct SDK handlers, and the scoped sudo permission on its own command.
- Web routes and their OpenAPI parameters, request and response schemas, including authentication headers and cookies. Runtime checks render the admin and login pages, verify rejection without valid credentials, and read aliases through both authentication channels following a successful login.

Run the scanner’s controlled regression cases with `python -m unittest discover -s tests/compat`.

Exit code **0** means the comparable observations matched. **1** identifies changed or missing Python symbols by import path and prints diffs for the curated observations. Existing signatures are compared exactly, including new optional parameters. **2** identifies a setup or runtime failure, including a built-in or example plugin that failed to load. Live Telegram connections, third-party plugin catalogs, and real account login are outside the probe’s coverage.
