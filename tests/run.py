"""Build and verify the single PagerMaid application in disposable installations."""

import argparse
import os
import secrets
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SUITES = ROOT / "tests" / "unified"


def run_suite(source):
    with tempfile.TemporaryDirectory(prefix="pagermaid-unified-test-") as scratch:
        work = Path(scratch)
        (work / "data").mkdir()
        (work / "plugins").mkdir()
        shutil.copy2(ROOT / "config.gen.yml", work / "config.gen.yml")
        shutil.copy2(ROOT / "config.gen.yml", work / "data/config.yml")
        shutil.copytree(ROOT / "languages/built-in", work / "languages/built-in")
        private_keys = {
            "STRING_SESSION",
            "API_HASH",
            "API_ID",
            "MIXPANEL_API",
            "PAGERMAID_SOURCE_DIR",
            "QRCODE_LOGIN",
        }
        env = {
            k: v
            for k, v in os.environ.items()
            if k not in private_keys and not k.startswith(("PGM_", "WEB_", "SENTRY_"))
        }
        env.update(
            PYTHONPATH=os.pathsep.join((str(ROOT), str(SUITES))),
            PYTHONUTF8="1",
            PYTHONDONTWRITEBYTECODE="1",
            API_ID="12345",
            API_HASH="00" * 16,
            PGM_ALLOW_ANALYTIC="false",
            PGM_ERROR_REPORT="false",
            PGM_LOG="false",
            WEB_LOGIN="false",
            WEB_ENABLE="false",
            WEB_SECRET_KEY=secrets.token_hex(24),
            PGM_LANGUAGE="en",
            SENTRY_DSN="",
        )
        name = ".".join(source.relative_to(ROOT).with_suffix("").parts)
        # Dump all thread stacks from the child if a regression wedges a
        # worker. Neither an uncooperative callback nor a stuck test teardown
        # should prevent the rest of this suite from being exercised.
        worker = (
            "import faulthandler,sys,unittest;"
            "faulthandler.dump_traceback_later(150,exit=True);"
            "unittest.main(module=None,argv=['unittest','-v',sys.argv[1]])"
        )
        try:
            return subprocess.run(
                [sys.executable, "-B", "-c", worker, name],
                cwd=work,
                env=env,
                check=False,
                timeout=180,
            ).returncode
        except subprocess.TimeoutExpired:
            print(f"Test module did not exit within 180s: {name}", file=sys.stderr)
            return 124


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--no-build",
        action="store_true",
        help="Use the current release and native extension",
    )
    options = parser.parse_args()
    if not options.no_build:
        subprocess.run(
            [sys.executable, "-B", str(ROOT / "build.py")], cwd=ROOT, check=True
        )
    failures = []
    suites = sorted(SUITES.glob("test_*.py"))
    if not suites:
        raise RuntimeError("No unified test modules found")
    for suite in suites:
        print(suite.name, flush=True)
        if run_suite(suite):
            failures.append(suite.name)
    if failures:
        print("Failed test modules:", ", ".join(failures), file=sys.stderr)
        return 1
    print(f"Passed {len(suites)} test modules for the single PagerMaid release.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
