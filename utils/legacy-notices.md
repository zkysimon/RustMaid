# Optional worker SDK notices

The worker uses the TeamPGM builds of Pyrogram and Telethon for Telegram layer 233. The `wheels/` directory contains wheels built from those SDK commits and wheels for their runtime dependencies, including the upstream metadata, copyright notices and license texts. `sources.txt` records the exact source revisions and dependency versions. Installing these wheels keeps the license files in each distribution’s `*.dist-info` directory.

| Python distribution | Source or release | License |
| --- | --- | --- |
| Pyrogram | [TeamPGM/pyrogram 1.5.14](https://github.com/TeamPGM/pyrogram/tree/cdd0860a0db19e9aa14af754a33ed110c5c3f97e) | LGPL-3.0-or-later. See COPYING, COPYING.lesser and NOTICE in the wheel. |
| Telethon | [TeamPGM/Telethon 1.5.0](https://github.com/TeamPGM/Telethon/tree/e0143b4d8750b67da638b1f3a55881477ddeed9d) | MIT |
| AMIS-Python | [TeamPGM/amis-python, historical pinned commit](https://github.com/TeamPGM/amis-python/tree/5ba7aac5b793f471e6818aefe21107a1b2088e8c) | Apache-2.0 |
| pyaes | 1.6.1 | MIT |
| python-socks | 3.2.1 | Apache-2.0 |
| rsa | 4.9.1 | Apache-2.0 |
| pyasn1 | 0.6.5 | BSD-2-Clause |
| async-timeout | 5.0.1 (CPython 3.10 only) | Apache-2.0 |
| Pillow | [12.3.0](https://pypi.org/project/Pillow/12.3.0/) (CPython 3.10), [13.0.0](https://pypi.org/project/Pillow/13.0.0/) (CPython 3.11 through 3.13) | MIT-CMU. The wheel includes bundled library notices in `*.dist-info/licenses/LICENSE`. |

The worker also creates shared storage, HTTP, scheduler, permission and configuration services at startup. The wheelhouse includes their runtime dependencies for the target Python and OS. Versions are recorded in `requirements.txt`, with full notices in the wheels.

| Distributions | License |
| --- | --- |
| APScheduler, tzlocal, pytz, simpleeval, PyYAML, anyio, exceptiongroup, h11, truststore, pydantic, pydantic-core, annotated-types, typing-inspection, FastAPI, annotated-doc | MIT |
| casbin, sqlitedict, tzdata, opentelemetry-api | Apache-2.0 (tzdata also includes IANA time zone data) |
| httpx2, httpcore2, idna, Starlette, Jinja2, MarkupSafe | BSD-3-Clause |
| typing-extensions | PSF-2.0 |

The system supplies CPython and its standard library under the PSF License Agreement. Each additional plugin and its dependencies carry their own licenses.
