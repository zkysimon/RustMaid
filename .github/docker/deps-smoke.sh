#!/usr/bin/env bash
set -euo pipefail
image=$(docker image inspect --format '{{.Id}}' "${1:?expected the RustMaid image}")
root=/rustmaid/workdir
volume=$(docker volume create)
trap 'docker volume rm "$volume" >/dev/null' EXIT
run() {
    docker run --rm -i --pull=never --network none --mount "type=volume,src=$volume,dst=$root" \
        -e PIP_NO_INDEX=1 -e PIP_NO_CACHE_DIR=1 -e PIP_DISABLE_PIP_VERSION_CHECK=1 \
        -e "PIP_FIND_LINKS=$root/wheels" "$@"
}

run "$image" init
run "$image" --root "$root/other" init
run --entrypoint sh "$image" -eu <<'SH'
test "$(id -u)" = 10001
test ! -w "$VIRTUAL_ENV"
test ! -w "$(python -I -c 'import sysconfig; print(sysconfig.get_path("purelib"))')"
mkdir wheels
python -I - <<'PY'
from base64 import urlsafe_b64encode
from hashlib import sha256
from zipfile import ZipFile

name = "rustmaid_offline_probe"
info = f"{name}-1.0.dist-info"
files = {
    f"{name}.py": b"VALUE = 37\n",
    f"{info}/METADATA": b"Metadata-Version: 2.1\nName: rustmaid-offline-probe\nVersion: 1.0\n\n",
    f"{info}/WHEEL": b"Wheel-Version: 1.0\nGenerator: rustmaid-smoke\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
}
with ZipFile(f"wheels/{name}-1.0-py3-none-any.whl", "w") as wheel:
    record = []
    for path, data in files.items():
        wheel.writestr(path, data)
        digest = urlsafe_b64encode(sha256(data).digest()).rstrip(b"=").decode("ascii")
        record.append(f"{path},sha256={digest},{len(data)}\n")
    wheel.writestr(f"{info}/RECORD", "".join(record) + f"{info}/RECORD,,\n")
PY
cat >check_import.py <<'PY'
import fractions, os, sys
from pathlib import Path
import pyrogram
import rustmaid_offline_probe as probe

target = Path(os.environ["PIP_TARGET"])
assert probe.VALUE == 37 and Path(probe.__file__).parent == target
search = [Path(p).resolve() for p in sys.path]
assert search.index(Path(fractions.__file__).resolve().parent) < search.index(target)
assert search.index(Path(pyrogram.__file__).resolve().parents[1]) < search.index(target)
PY
cat >plugins/deps_probe.py <<'PY'
import importlib.util, os, runpy, subprocess, sys, sysconfig
from pathlib import Path
from pagermaid import bot
from pagermaid.utils import pip_install
from pyrogram import filters

abi = f"{sys.implementation.cache_tag}-{sysconfig.get_platform()}"
assert abi == Path("/opt/rustmaid/legacy/PYTHON-ABI.txt").read_text().strip().replace(" ", "-")
expected = os.environ.get("EXPECTED_TARGET", Path(os.environ["RUSTMAID_LEGACY_DEPS"]) / abi)
assert Path(os.environ["PIP_TARGET"]) == Path.cwd() / expected
mode = os.environ["DEPS_PROBE"]
if mode != "persisted":
    assert importlib.util.find_spec("rustmaid_offline_probe") is None
    if mode == "helper":
        assert pip_install("rustmaid-offline-probe", alias="rustmaid_offline_probe")
    else:
        subprocess.run(["pip", "install", "rustmaid-offline-probe"], cwd="/tmp", check=True)
check = Path(os.environ["PIP_FIND_LINKS"]).parent / "check_import.py"
runpy.run_path(str(check))
subprocess.run([sys.executable, str(check)], cwd="/tmp", check=True)

@bot.on_message(filters.command("depsprobe"))
async def probe(client, message):
    pass
PY
cp plugins/deps_probe.py other/plugins/
SH

status() {
    local mode=$1 instance=$2
    shift 2
    run -e "DEPS_PROBE=$mode" "$@" "$image" --root "$instance" apt status --json |
        jq -es 'length == 1 and (.[0] | .load_errors == [] and any(.registrations[];
            .plugin == "deps_probe" and .dialect == "pyro")) or error("Dependency probe failed: \(.)")' >/dev/null
}
status helper "$root"
status direct "$root/other"
run -e 'PIP_TARGET=custom target' --entrypoint python "$image" -m pip install rustmaid-offline-probe
run --entrypoint sh "$image" -ec 'rm wheels/rustmaid_offline_probe-1.0-py3-none-any.whl'
status persisted "$root"
status persisted "$root" -e 'PIP_TARGET=custom target' -e 'EXPECTED_TARGET=custom target'
