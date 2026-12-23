"""Offline companion-wheel tests. Optional real wheelhouse:
RUSTMAID_TEST_SDK_WHEELHOUSE=/path/to/legacy/wheels python -I -B utils/test-sdk-bytecode.py
"""
import base64
import csv
import hashlib
import importlib.util
import io
import marshal
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
import zipfile

GENERATOR = Path(__file__).with_name("build-sdk-bytecode.py").resolve()
REAL = os.environ.get("RUSTMAID_TEST_SDK_WHEELHOUSE")
DIST = "rustmaid_sdk_bytecode-1.0"
WHEEL = f"{DIST}-cp{sys.version_info.major}{sys.version_info.minor}-none-any.whl"
TAG = sys.implementation.cache_tag


def build(directory, seed="123", success=True):
    run = subprocess.run([sys.executable, "-I", "-B", str(GENERATOR), str(directory)],
                         env={**os.environ, "PYTHONHASHSEED": seed},
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if success:
        if run.returncode:
            raise AssertionError(run.stderr.decode(errors="replace"))
        return directory / WHEEL
    if not run.returncode or (directory / WHEEL).exists():
        raise AssertionError("invalid source produced a companion")
    return run.stderr.decode(errors="replace")


def fixture(directory, package, extra=(), source=b"MARKER = 'original'\nVALUES = frozenset({'x', 'y', 'z'})\n"):
    # Minimal synthetic wheels. Compilation must not execute module contents.
    output = directory / f"{package}-1.0-py3-none-any.whl"
    metadata = f"Metadata-Version: 2.1\nName: {package}\nVersion: 1.0\n"
    with zipfile.ZipFile(output, "w") as wheel:
        wheel.writestr(f"{package}/__init__.py", source)
        wheel.writestr(f"{package}/nested.py", b"def nested():\n    return lambda: {1, 2, 3}\n")
        wheel.writestr(f"{package}-1.0.dist-info/METADATA", metadata)
        for name, content in extra:
            wheel.writestr(name, content)
    return output


def compare_cache(wheel_path, source_wheels):
    sources = {}
    for path in source_wheels:
        with zipfile.ZipFile(path) as archive:
            for name in archive.namelist():
                if name.endswith(".py") and name.startswith(("pyrogram/", "telethon/")):
                    source = archive.read(name)
                    parent, base = name.rsplit("/", 1)
                    cache = f"{parent}/__pycache__/{base[:-3]}.{TAG}.pyc"
                    sources[cache] = (name, source)
    with zipfile.ZipFile(wheel_path) as wheel:
        assert set(wheel.namelist()) == set(sources) | {
            f"{DIST}.dist-info/{name}" for name in ("METADATA", "WHEEL", "RECORD")
        }
        records = list(csv.reader(io.StringIO(wheel.read(f"{DIST}.dist-info/RECORD").decode("utf-8"))))
        assert {row[0] for row in records} == set(wheel.namelist())
        for name, digest, length in records:
            info = wheel.getinfo(name)
            assert info.date_time == (1980, 1, 1, 0, 0, 0)
            assert stat.S_IMODE(info.external_attr >> 16) == 0o644
            content = wheel.read(name)
            if name.endswith("/RECORD"):
                assert not digest and not length
            else:
                assert digest == "sha256=" + base64.urlsafe_b64encode(hashlib.sha256(content).digest()).rstrip(b"=").decode()
                assert int(length) == len(content)
            if name in sources:
                filename, source = sources[name]
                assert content[:4] == importlib.util.MAGIC_NUMBER
                assert content[4:8] == b"\x03\0\0\0"
                assert content[8:16] == importlib.util.source_hash(source)
                code = marshal.loads(content[16:])
                assert code == compile(source, filename, "exec", dont_inherit=True, optimize=0)
                def verify_filenames(obj):
                    assert obj.co_filename == filename
                    for constant in obj.co_consts:
                        if isinstance(constant, type(code)):
                            verify_filenames(constant)
                verify_filenames(code)
    return sources


class Bytecode(unittest.TestCase):
    def test_reproducible_and_checked_fallback(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            dirs = [root / "build-a", root / "different-build-root"]
            wheels = []
            for directory, seed in zip(dirs, ("123", "456")):
                directory.mkdir()
                inputs = [fixture(directory, package, source=b"MARKER = 'original'\nraise RuntimeError('do not import SDK while compiling')\n")
                          for package in ("pyrogram", "telethon")]
                before = {p: p.read_bytes() for p in inputs}
                wheels.append(build(directory, seed))
                self.assertEqual(before, {p: p.read_bytes() for p in inputs})
                compare_cache(wheels[-1], inputs)
            self.assertEqual(wheels[0].read_bytes(), wheels[1].read_bytes())

            # Execute only a separate harmless fixture in a disposable sandbox.
            # Use -B so checked/mismatched caches are never rewritten.
            srcdir = root / "harmless"
            srcdir.mkdir()
            inputs = [fixture(srcdir, name) for name in ("pyrogram", "telethon")]
            cachewheel = build(srcdir)
            installed = root / "installed"
            installed.mkdir()
            for archive in (*inputs, cachewheel):
                with zipfile.ZipFile(archive) as wheel:
                    wheel.extractall(installed)
            source = installed / "pyrogram/__init__.py"
            cache = installed / f"pyrogram/__pycache__/__init__.{TAG}.pyc"
            original_cache = cache.read_bytes()
            def execute(expected):
                code = ("import sys; sys.path.insert(0,sys.argv[1]); import pyrogram; "
                        "assert pyrogram.MARKER==sys.argv[2]; print(pyrogram.__cached__)")
                run = subprocess.run([sys.executable, "-I", "-S", "-B", "-c", code, str(installed), expected],
                                     capture_output=True, text=True, check=True)
                self.assertEqual(Path(run.stdout.strip()), cache)
            execute("original")
            source.write_text("MARKER = 'new source'\n")
            execute("new source")   # changed source invalidates a checked cache
            self.assertEqual(cache.read_bytes(), original_cache)
            source.write_text("MARKER = 'magic mismatch fallback'\n")
            cache.write_bytes(b"\0\0\0\0" + original_cache[4:8] +
                              importlib.util.source_hash(source.read_bytes()) + original_cache[16:])
            altered = cache.read_bytes()
            execute("magic mismatch fallback")   # matching source hash but wrong ABI magic
            self.assertEqual(cache.read_bytes(), altered)

    def test_reject_unsafe_input(self):
        bad_entries = [
            ("../escape.py", b"pass"),
            ("/absolute.py", b"pass"),
            ("pyrogram/nul.py", b"pass"),
            ("pyrogram/NESTED.py", b"pass"),
            ("pyrogram/__pycache__/existing.pyc", b"x"),
            ("pyrogram/nested.py/other.py", b"pass"),
            ("pyrogram/unsafe\\path.py", b"pass"),
            ("elsewhere.py", b"pass"),
            ("pyrogram/syntax_error.py", b"not valid python syntax!"),
        ]
        link = zipfile.ZipInfo("pyrogram/symlink.py")
        link.create_system = 3
        link.external_attr = (stat.S_IFLNK | 0o777) << 16
        bad_entries.append((link, b"../outside"))
        for extra in bad_entries:
            with self.subTest(extra=extra), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                fixture(root, "pyrogram", [extra])
                fixture(root, "telethon")
                build(root, success=False)

    @unittest.skipUnless(REAL, "requires full local locked wheelhouse")
    def test_real_wheelhouse_bytecode_install(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            copies = [root / "a", root / "different-b"]
            original = sorted(Path(REAL).glob("*.whl"))
            original = [p for p in original if not p.name.startswith("rustmaid_sdk_bytecode-")]
            companions = []
            for directory, seed in zip(copies, ("111", "999")):
                directory.mkdir()
                for source in original:
                    shutil.copy2(source, directory)
                companions.append(build(directory, seed))
            self.assertEqual(companions[0].read_bytes(), companions[1].read_bytes())
            inputs = [p for p in original if p.name.startswith(("pyrogram-", "telethon-"))]
            sources = compare_cache(companions[0], inputs)
            self.assertGreater(len(sources), 1000)
            installed = root / "target"
            wheels = sorted(copies[0].glob("*.whl"))
            requirements = root / "requirements.txt"
            requirements.write_text("".join(f"{p.name.split('-')[0]}=={p.name.split('-')[1]} --hash=sha256:{hashlib.sha256(p.read_bytes()).hexdigest()}\n"
                                            for p in wheels))
            subprocess.run([sys.executable, "-I", "-m", "pip", "--isolated", "install", "--no-cache-dir", "--quiet", "--no-input",
                            "--no-index", "--no-deps", "--only-binary=:all:", "--require-hashes", "--no-compile", "--ignore-installed",
                            "--target", str(installed), "--find-links", str(copies[0]), "-r", str(requirements)],
                           check=True)
            with zipfile.ZipFile(companions[0]) as wheel:
                for cache, (name, source) in sources.items():
                    self.assertEqual((installed / name).read_bytes(), source)
                    self.assertEqual((installed / cache).read_bytes(), wheel.read(cache))
            # Real pinned SDK import through normal CPython checked-cache loader.
            # To verify it uses (rather than ignores) checked caches, forbid
            # source_to_code specifically for those two original source trees.
            checker = """
import importlib.machinery, pathlib, sys
site=pathlib.Path(sys.argv[1])
sys.path.insert(0,str(site))
original=importlib.machinery.SourceFileLoader.source_to_code
def source_to_code(loader,data,path,*args,**kwargs):
    p=pathlib.Path(path)
    if p.is_relative_to(site/'pyrogram') or p.is_relative_to(site/'telethon'):
        raise AssertionError(f'compiled instead of loading companion cache: {p}')
    return original(loader,data,path,*args,**kwargs)
importlib.machinery.SourceFileLoader.source_to_code=source_to_code
import pyrogram,telethon
assert pathlib.Path(pyrogram.__file__).is_relative_to(site/'pyrogram')
assert pathlib.Path(telethon.__file__).is_relative_to(site/'telethon')
print(pyrogram.__version__, telethon.__version__)
"""
            subprocess.run([sys.executable, "-I", "-B", "-c", checker, str(installed)], check=True)


if __name__ == "__main__":
    unittest.main()
