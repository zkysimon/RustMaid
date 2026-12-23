"""Build an optional CPython-specific checked-source cache wheel for the two SDKs.

No SDK module is imported or run. Compile only Python source read from the exact
upstream wheels already produced by package.sh, never a checkout or installed
environment. The original wheels, license notices and source remain intact.
"""
import base64
import csv
import email.parser
import hashlib
import importlib.util
import io
import marshal
import os
from pathlib import Path, PurePosixPath
import re
import stat
import struct
import subprocess
import sys
import tempfile
import zipfile

PACKAGES = ("pyrogram", "telethon")
DISTRIBUTION = "rustmaid_sdk_bytecode"
VERSION = "1.0"
MAX_MEMBERS = 15_000
MAX_SOURCE = 16 * 1024 * 1024
MAX_TOTAL = 128 * 1024 * 1024
MAX_OUTPUT = 256 * 1024 * 1024
FIXED_TIME = (1980, 1, 1, 0, 0, 0)
COMPONENT = re.compile(r"[A-Za-z0-9_.+-]+")
PIN_VERSION = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.+]*")


def ensure(condition, reason):
    if not condition:
        raise ValueError(reason)


def safe_member(info):
    name = info.filename
    # Restrict to the portable canonical filesystem subset; do not extract ZIPs.
    # Use orig_filename to reject embedded NULs hidden by ZipInfo.filename.
    ensure(name == info.orig_filename and len(name) <= 1024, "invalid wheel member")
    ensure(not info.flag_bits & 1, "encrypted wheel member")
    mode = stat.S_IFMT(info.external_attr >> 16)
    ensure(mode in (0, stat.S_IFREG, stat.S_IFDIR), "linked/special wheel member")
    ensure(mode != stat.S_IFDIR or info.is_dir(), "inconsistent wheel directory")
    ensure(mode != stat.S_IFREG or not info.is_dir(), "inconsistent wheel file")
    name = name.removesuffix("/")
    for part in name.split("/"):
        ensure(COMPONENT.fullmatch(part) and part not in (".", "..") and not part.endswith("."),
               "unsafe wheel path")
        ensure(not re.fullmatch(r"(?:con|prn|aux|nul|com[0-9]|lpt[0-9])", part.split(".")[0], re.I),
               "reserved wheel path")
    return name


def inspect(archive, package, wheel_name):
    members = {}
    names = set()
    total = 0
    entries = archive.infolist()
    ensure(0 < len(entries) <= MAX_MEMBERS, "oversized SDK member list")
    for info in entries:
        name = safe_member(info)
        key = name.casefold()
        ensure(key not in names, "duplicate SDK wheel member")
        names.add(key)
        ensure(info.file_size <= MAX_SOURCE, "oversized SDK member")
        total += info.file_size
        ensure(total <= MAX_TOTAL, "oversized SDK wheel")
        if info.is_dir():
            continue
        # Any cache already supplied in the original wheel would overlap RECORD
        # ownership. Fail rather than replacing even an apparently identical one.
        ensure(not name.endswith((".pyc", ".pyo")) and "__pycache__" not in name.split("/"),
               "SDK already contains bytecode")
        members[name] = info
    # A file may not also be a parent directory (including case aliases).
    files = {name.casefold() for name in members}
    for name in names:
        parts = name.split("/")
        ensure(all("/".join(parts[:i]) not in files for i in range(1, len(parts))),
               "SDK file/directory path conflict")

    metadata = [name for name in members if re.fullmatch(r"[^/]+\.dist-info/METADATA", name)]
    ensure(len(metadata) == 1, "missing or duplicate SDK metadata")
    raw = archive.read(members[metadata[0]])
    ensure(len(raw) <= 1024 * 1024, "oversized SDK metadata")
    msg = email.parser.BytesParser().parsebytes(raw, headersonly=True)
    names = msg.get_all("Name", [])
    versions = msg.get_all("Version", [])
    ensure(len(names) == len(versions) == 1 and names[0].lower() == package,
           "unexpected SDK distribution")
    version = versions[0]
    ensure(PIN_VERSION.fullmatch(version) and wheel_name.startswith(f"{package}-{version}-")
           and metadata[0] == f"{package}-{version}.dist-info/METADATA", "SDK version mismatch")
    sources = {name: info for name, info in members.items()
               if name.startswith(package + "/") and name.endswith(".py")}
    ensure(package + "/__init__.py" in sources, "missing SDK source module")
    # No transformed .data/purelib install paths. Only direct SDK source files
    # are covered, so the cache-to-source mapping is exactly the wheel mapping.
    ensure(all(name in sources or not name.endswith(".py") for name in members),
           "unexpected Python source outside SDK package")
    return version, sources


def record_hash(data):
    return "sha256=" + base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode("ascii")


def write_member(wheel, name, data, records):
    info = zipfile.ZipInfo(name, FIXED_TIME)
    info.create_system = 3
    info.external_attr = (stat.S_IFREG | 0o644) << 16
    info.compress_type = zipfile.ZIP_DEFLATED
    wheel.writestr(info, data, compresslevel=9)
    records.append((name, record_hash(data), len(data)))


def cache_for(name, source, tag):
    path = PurePosixPath(name)
    cache = str(path.parent / "__pycache__" / f"{path.stem}.{tag}.pyc")
    # Equivalent to py_compile.CHECKED_HASH. Source bytes (including PEP 263
    # encodings) determine the CPython hash; code has no absolute build path.
    code = compile(source, name, "exec", dont_inherit=True, optimize=0)
    header = importlib.util.MAGIC_NUMBER + struct.pack("<I", 3) + importlib.util.source_hash(source)
    data = header + marshal.dumps(code)
    ensure(data[:4] == importlib.util.MAGIC_NUMBER and data[4:8] == b"\x03\0\0\0"
           and data[8:16] == importlib.util.source_hash(source), "invalid checked-hash cache")
    return cache, data


def build(wheelhouse):
    ensure(sys.implementation.name == "cpython" and (3, 10) <= sys.version_info[:2] <= (3, 13),
           "requires target CPython 3.10 through 3.13")
    ensure(sys.flags.no_site and sys.flags.no_user_site and sys.flags.dont_write_bytecode
           and sys.flags.optimize == 0 and sys.flags.hash_randomization == 0
           and os.environ.get("PYTHONHASHSEED") == "0",
           "compile in the fixed-seed sterile subprocess")
    tag = sys.implementation.cache_tag
    python_tag = f"cp{sys.version_info.major}{sys.version_info.minor}"
    wheel_tag = f"{python_tag}-none-any"
    output = wheelhouse / f"{DISTRIBUTION}-{VERSION}-{wheel_tag}.whl"
    ensure(not any(wheelhouse.glob(f"{DISTRIBUTION}-*.whl")), "companion wheel already exists")
    dist_info = f"{DISTRIBUTION}-{VERSION}.dist-info"
    records = []
    dependencies = []
    generated = set()
    total = 0
    # Temp output in the target filesystem; publish atomically only when whole.
    with tempfile.TemporaryDirectory(dir=wheelhouse) as temp:
        candidate = Path(temp) / output.name
        with zipfile.ZipFile(candidate, mode="w") as wheel:
            for package in PACKAGES:
                candidates = sorted(wheelhouse.glob(package + "-*.whl"))
                ensure(len(candidates) == 1 and candidates[0].is_file() and not candidates[0].is_symlink(),
                       f"expected one original {package} wheel")
                ensure(candidates[0].stat().st_size <= MAX_TOTAL, "oversized SDK archive")
                with zipfile.ZipFile(candidates[0]) as archive:
                    version, sources = inspect(archive, package, candidates[0].name)
                    dependencies.append(f"Requires-Dist: {package} (=={version})")
                    for name, info in sorted(sources.items()):
                        source = archive.read(info)
                        ensure(len(source) == info.file_size, "truncated SDK source")
                        cache, data = cache_for(name, source, tag)
                        ensure(cache.casefold() not in generated, "duplicate generated cache")
                        generated.add(cache.casefold())
                        total += len(data)
                        ensure(total <= MAX_OUTPUT and len(generated) <= MAX_MEMBERS,
                               "oversized generated caches")
                        write_member(wheel, cache, data, records)
            metadata = "\n".join([
                "Metadata-Version: 2.1",
                "Name: rustmaid-sdk-bytecode",
                f"Version: {VERSION}",
                "Summary: Checked-source CPython caches of the bundled RustMaid SDK wheels",
                *dependencies,
                "",
                "Generated bytecode only; source and license notice files remain in the exact SDK wheels.",
                "",
            ]).encode("ascii")
            write_member(wheel, f"{dist_info}/METADATA", metadata, records)
            wheel_metadata = f"Wheel-Version: 1.0\nGenerator: rustmaid-sdk-bytecode\nRoot-Is-Purelib: true\nTag: {wheel_tag}\n"
            write_member(wheel, f"{dist_info}/WHEEL", wheel_metadata.encode("ascii"), records)
            record = io.StringIO(newline="")
            writer = csv.writer(record, lineterminator="\n")
            writer.writerows(records)
            writer.writerow((f"{dist_info}/RECORD", "", ""))
            write_member(wheel, f"{dist_info}/RECORD", record.getvalue().encode("utf-8"), [])
        os.replace(candidate, output)
    print(f"{output.name}: {len(generated)} checked-source caches ({total} bytes)")


def main():
    # The outer invocation uses -I, which ignores PYTHONHASHSEED. A sterile
    # child uses -S/-s instead, with an empty working directory and no ambient
    # Python import settings. Keep only OS loading essentials on Windows/Linux.
    ensure(len(sys.argv) in (2, 3), "usage: build-sdk-bytecode.py WHEELHOUSE")
    wheelhouse = Path(sys.argv[1]).resolve()
    ensure(wheelhouse.is_dir(), "wheelhouse does not exist")
    if len(sys.argv) == 3:
        ensure(sys.argv[2] == "--compile", "unknown operation")
        build(wheelhouse)
        return
    env = {key: os.environ[key] for key in ("PATH", "LD_LIBRARY_PATH", "SYSTEMROOT", "WINDIR")
           if key in os.environ}
    env["PYTHONHASHSEED"] = "0"
    with tempfile.TemporaryDirectory() as neutral:
        # -c uses the neutral cwd as sys.path[0]; run_path on a plain file
        # does not add the potentially shadowing build-script directory.
        launcher = "import runpy,sys; sys.argv=sys.argv[1:]; runpy.run_path(sys.argv[0],run_name='__main__')"
        subprocess.run([sys.executable, "-S", "-s", "-B", "-c", launcher,
                        str(Path(__file__).resolve()), str(wheelhouse), "--compile"],
                       cwd=neutral, env=env, check=True)


if __name__ == "__main__":
    main()
