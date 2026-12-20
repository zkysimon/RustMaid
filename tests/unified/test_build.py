import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
import venv
from pathlib import Path
from unittest.mock import patch

import build
from tools import native_build


def write(root, relative, contents):
    path = root / relative
    path.parent.mkdir(exist_ok=True, parents=True)
    path.write_text(contents, encoding="utf-8")
    return path


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.folder = Path(temp.name).resolve()
        self.source = self.folder / "source"
        self.output = self.folder / "instance"
        for name in build.REQUIRED:
            write(self.source, name, name)
        native = {}
        for name in [
            native_build.extension_name(),
            "bin/pagermaid.exe" if os.name == "nt" else "bin/pagermaid",
        ]:
            native[Path(name)] = write(self.folder / "compiled", name, "binary fixture")
        mocked = patch.object(build, "build_native", return_value=native)
        self.compile = mocked.start()
        self.addCleanup(mocked.stop)

    def generate(self, **options):
        return build.build(self.output, self.source, **options)

    def test_allowlist_and_incremental_update(self):
        assets = (
            "pagermaid/common/reload.py",
            "native/runtime.h",
            "docs/external-libraries.md",
            "LICENSES/PagerMaid-Modify.txt",
            "languages/built-in/en.yml",
            "pagermaid/web/html/footer.html",
        )
        excluded = (
            "shared/hidden.py",
            "backends/pyro/private.py",
            "build/PagerMaid-Modify/config.yml",
            "config.yml",
            "data/bot.session",
            "plugins/sample.py",
            ".env",
            "languages/custom.yml",
            "pyvenv.cfg",
            ".venv/Lib/site-packages/copied.py",
            "pagermaid/__pycache__/cache.py",
            "pagermaid/scratch/pyvenv.cfg",
            "pagermaid/scratch/__init__.py",
            "pagermaid/scratch/leak.py",
            "pagermaid/accident.log",
            "native/test.exe",
            "docs/debug.log",
            "scratch.txt",
        )
        for name in (*assets, *excluded):
            write(self.source, name, "fixture")
        total, changed, stale = self.generate()
        self.assertEqual((changed, stale), (total, 0))
        manifest = self.output / build.MANIFEST
        managed = json.loads(manifest.read_text(encoding="utf-8"))["files"]
        for name in assets:
            self.assertEqual(managed[name], native_build.digest(self.output / name))
        for name in excluded:
            self.assertFalse((self.output / name).exists(), name)
        before = manifest.stat().st_mtime_ns
        self.assertEqual(self.generate(), (total, 0, 0))
        self.assertEqual(manifest.stat().st_mtime_ns, before)
        state = [
            "config.yml",
            "data/bot.session",
            "plugins/sample.py",
            "languages/custom.yml",
            ".venv/pyvenv.cfg",
        ]
        for name in state:
            write(self.output, name, "instance")
        (self.source / "pagermaid/common/reload.py").unlink()
        write(self.source, "native/runtime.h", "updated")
        self.assertEqual(self.generate(), (total - 1, 1, 1))
        self.assertFalse((self.output / "pagermaid/common/reload.py").exists())
        for name in state:
            self.assertEqual((self.output / name).read_text(), "instance")

    def test_force_and_conflicts(self):
        self.generate()
        write(self.output, "pagermaid/__main__.py", "edited")
        with self.assertRaisesRegex(ValueError, "Local file"):
            self.generate()
        self.generate(force=True)
        self.assertEqual(
            (self.output / "pagermaid/__main__.py").read_text(), "pagermaid/__main__.py"
        )
        write(self.output, "pagermaid/extra.py", "user file")
        write(self.source, "pagermaid/extra.py", "new release file")
        with self.assertRaisesRegex(ValueError, "Local file"):
            self.generate(force=True)
        self.assertEqual((self.output / "pagermaid/extra.py").read_text(), "user file")

    def test_manifest_cannot_claim_instance_state(self):
        self.generate()
        target = write(self.output, "plugins/example.py", "user file")
        manifest = self.output / build.MANIFEST
        state = json.loads(manifest.read_text(encoding="utf-8"))
        state["files"]["plugins/example.py"] = native_build.digest(target)
        manifest.write_text(json.dumps(state), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "manifest entry"):
            self.generate(force=True)
        self.assertEqual(target.read_text(), "user file")

    def test_native_source_and_artifact_are_published_together(self):
        self.generate()
        manifest = self.output / build.MANIFEST
        original = manifest.read_bytes()
        header = write(self.source, "native/runtime.h", "before compile")

        def concurrent_edit(*args, **kwargs):
            header.write_text("after compile", encoding="utf-8")
            return self.compile.return_value

        self.compile.side_effect = concurrent_edit
        with self.assertRaisesRegex(ValueError, "Native source changed"):
            self.generate()
        self.assertEqual(manifest.read_bytes(), original)
        self.assertFalse((self.output / "native/runtime.h").exists())

    def test_failed_publication_can_be_retried_and_lock_excludes_second_writer(self):
        self.generate()
        original = (self.output / build.MANIFEST).read_bytes()
        write(self.source, "build.py", "new builder")
        write(self.source, "requirements.txt", "new requirements")
        replace = os.replace

        def fail_once(source, target):
            if (
                Path(source).parent.name == "next"
                and Path(target).name == "requirements.txt"
            ):
                raise OSError("simulated write failure")
            return replace(source, target)

        with (
            patch.object(os, "replace", side_effect=fail_once),
            self.assertRaises(OSError),
        ):
            self.generate()
        self.assertEqual((self.output / build.MANIFEST).read_bytes(), original)
        self.assertEqual((self.output / "build.py").read_text(), "build.py")
        with build.build_lock(self.output / build.LOCK), self.assertRaises(OSError):
            self.generate()
        self.assertEqual(self.generate()[1:], (2, 0))


class NativeCacheTests(unittest.TestCase):
    def test_python_abi_header_flags_and_rebuild(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            driver = write(root, "compiler", "compiler")
            header = write(root, "native/runtime.h", "first")
            write(root, "native/router.cpp", "extension")
            launcher = (
                "launcher_windows.cpp" if os.name == "nt" else "launcher_posix.cpp"
            )
            write(root, "native/" + launcher, "entry")

            def compile_fixture(command, *, cwd, env, check):
                write(cwd, command[-1], str(command) + header.read_text())

            with (
                patch.object(native_build, "compiler", return_value=driver),
                patch.object(subprocess, "run", side_effect=compile_fixture) as run,
            ):
                native_build.build_native(root, extension_only=True)
                extension = root / native_build.extension_name()
                self.assertTrue(extension.is_file())
                timestamp = extension.stat().st_mtime_ns
                native_build.build_native(root)
                self.assertEqual(run.call_count, 2)
                self.assertEqual(extension.stat().st_mtime_ns, timestamp)
                header.write_text("second", encoding="utf-8")
                native_build.build_native(root)
                self.assertEqual(run.call_count, 3)
                native_build.build_native(root, extension_only=True, debug=True)
                self.assertEqual(run.call_count, 4)
                native_build.build_native(root, rebuild=True)
                self.assertEqual(run.call_count, 6)


class LauncherTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.temp.cleanup)
        cls.folder = Path(cls.temp.name).resolve()
        cls.release = cls.folder / "installation"
        try:
            build.build(cls.release)
        except ValueError as error:
            if "compiler unavailable" in str(error):
                raise unittest.SkipTest(
                    "build once with --cxx or set CXX to test the real launcher"
                ) from error
            raise
        cls.name = Path("bin") / ("pagermaid.exe" if os.name == "nt" else "pagermaid")

    def test_real_application_first_start(self):
        env = dict(os.environ, PAGERMAID_PYTHON=sys.executable)
        config = self.release / "data/config.yml"
        for command, cwd in (
            ([self.release / self.name], self.folder),
            ([sys.executable, "-m", "pagermaid"], self.release),
        ):
            with self.subTest(command=command):
                result = subprocess.run(
                    command,
                    check=False,
                    cwd=cwd,
                    env=env,
                    capture_output=True,
                    timeout=60,
                )
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertTrue(config.is_file(), result.stderr)
                self.assertEqual(
                    config.read_bytes(), (self.release / "config.gen.yml").read_bytes()
                )
                config.unlink()

    def test_venv_pid_arguments_and_exit_code(self):
        root = self.folder / "portable installation"
        (root / "bin").mkdir(parents=True)
        shutil.copy2(self.release / self.name, root / self.name)
        extension = native_build.extension_name()
        shutil.copy2(self.release / extension, root / extension)
        write(root, "pagermaid/__init__.py", "")
        write(
            root,
            "pagermaid/__main__.py",
            """
import json, os, sys, venv_probe
import _pagermaid_native
print(json.dumps([os.getpid(), sys.executable, sys.prefix, sys.argv[1:], os.getcwd(),
                  os.environ["PAGERMAID_TEST_VALUE"], venv_probe.value, _pagermaid_native.__file__,
                  [sys._base_executable, sys.base_prefix]]))
raise SystemExit(23)
""",
        )
        local = root / ".venv"
        venv.EnvBuilder(symlinks=os.name != "nt").create(local)
        python = local / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
        site, base_info = json.loads(
            subprocess.check_output(
                [
                    python,
                    "-c",
                    "import json, sys, sysconfig; print(json.dumps([sysconfig.get_path('purelib'), [sys._base_executable, sys.base_prefix]]))",
                ]
            )
        )
        write(Path(site), "venv_probe.py", "value = 17")
        args = ["--probe", "two words", 'quote"and\\slash', "東京", ""]
        for settings in (
            {},
            {"VIRTUAL_ENV": str(local)},
            {
                "PAGERMAID_PYTHON": str(python),
                "VIRTUAL_ENV": str(self.folder / "unused"),
            },
        ):
            with self.subTest(settings=settings):
                env = os.environ.copy()
                env.pop("PAGERMAID_PYTHON", None)
                env.pop("VIRTUAL_ENV", None)
                env.update(settings, PAGERMAID_TEST_VALUE="forwarded")
                with subprocess.Popen(
                    [root / self.name, *args],
                    cwd=self.folder,
                    env=env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                ) as child:
                    out, err = child.communicate(timeout=60)
                    self.assertEqual(child.returncode, 23, err)
                    pid, exe, prefix, argv, cwd, marker, value, module, base = (
                        json.loads(out)
                    )
                    self.assertEqual(pid, child.pid)
                self.assertEqual(Path(exe), python)
                self.assertEqual(Path(prefix), local)
                self.assertEqual(argv, args)
                self.assertEqual(Path(cwd), root)
                self.assertEqual((marker, value), ("forwarded", 17))
                self.assertEqual(Path(module), root / extension)
                self.assertEqual(list(map(Path, base)), list(map(Path, base_info)))

    @unittest.skipUnless(os.name == "nt", "Windows in-use executable replacement")
    def test_live_update_of_mapped_launcher_and_extension(self):
        source = self.folder / "update sources"
        instance = self.folder / "running instance"
        # Use the real application update worker and installer on a disposable
        # venv. A generation stamp in each PE image identifies the mapped code.
        needed = build.REQUIRED | {
            "pagermaid/common/update.py",
            "pagermaid/utils/_eval.py",
            "pagermaid/utils/_package.py",
            "pagermaid_compat/context.py",
        }
        for name in needed:
            target = source / name
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(self.release / name, target)
        write(source, "pagermaid/__init__.py", "")
        write(source, "pagermaid/utils/__init__.py", "")
        write(source, "requirements.txt", "# offline fixture\n")
        write(
            source,
            "native/router.cpp",
            """
#include <Python.h>
#include "runtime.h"
static PyModuleDef module = {PyModuleDef_HEAD_INIT, "_pagermaid_native", nullptr, -1, nullptr};
PyMODINIT_FUNC PyInit__pagermaid_native() {
    auto result = PyModule_Create(&module);
    if (result && PyModule_AddIntConstant(result, "generation", GENERATION) < 0) {
        Py_DECREF(result);
        return nullptr;
    }
    return result;
}
""",
        )
        write(
            source,
            "pagermaid/__main__.py",
            """
import asyncio, ctypes, os, subprocess, sys
from pathlib import Path
import _pagermaid_native
from pagermaid.common.update import update
from tools.native_build import build_lock

current_module = ctypes.windll.kernel32.GetModuleHandleW
current_module.restype = ctypes.c_void_p
launcher = ctypes.WinDLL("pagermaid.exe", handle=current_module(None))

def generation():
    return _pagermaid_native.generation, launcher.fixture_generation()

if sys.argv[1:] == ["--probe"]:
    print(*generation())
    raise SystemExit()

assert generation() == (1, 1)
manifest = Path(".pagermaid-build.json")
initial = manifest.read_bytes()
if sys.argv[1:] == ["--rollback"]:
    import build
    from unittest.mock import patch
    replace = build.replace_generated_file
    def fail_commit(candidate, target, retirement_dir):
        if target == Path.cwd() / build.MANIFEST and candidate.parent.name == "next":
            raise OSError("simulated commit failure")
        replace(candidate, target, retirement_dir)
    with patch.object(build, "replace_generated_file", fail_commit):
        try:
            build.build(Path.cwd(), Path(os.environ["PAGERMAID_SOURCE_DIR"]))
        except OSError as error:
            assert str(error) == "simulated commit failure", error
        else:
            raise AssertionError("expected the simulated commit failure")
    assert manifest.read_bytes() == initial
    assert subprocess.check_output([Path.cwd() / "bin/pagermaid.exe", "--probe"]).strip() == b"1 1"
    print("mapped image rollback passed")
    raise SystemExit()

with build_lock(Path(".pagermaid-build.lock")):
    try:
        asyncio.run(update())
    except subprocess.CalledProcessError:
        pass
    else:
        raise AssertionError("a second writer acquired the release lock")
assert manifest.read_bytes() == initial
asyncio.run(update())
assert generation() == (1, 1), "running process lost its original mapped code"
probe = subprocess.check_output([Path.cwd() / "bin/pagermaid.exe", "--probe"])
assert probe.strip() == b"2 2", probe
print("live update and second launch passed")
""",
        )
        entry = (source / "native/launcher_windows.cpp").read_text(encoding="utf-8")

        def generation(version):
            write(source, "native/runtime.h", f"#define GENERATION {version}\n")
            export = 'extern "C" __declspec(dllexport) int fixture_generation()'
            write(
                source,
                "native/launcher_windows.cpp",
                entry + f"\n{export} {{ return {version}; }}\n",
            )

        generation(1)
        cxx = native_build.compiler(
            None, native_build.cache_directory(build.ROOT) / "compiler.txt"
        )
        build.build(instance, source, cxx=cxx)
        previous = build.read_manifest(instance)
        generation(2)
        state = write(instance, "data/bot.session", "disposable instance bytes")
        local_file = write(instance, ".pagermaid-retired-unrelated/keep", "user file")
        runtime = self.folder / "update venv"
        venv.EnvBuilder(with_pip=True).create(runtime)
        env = dict(
            os.environ,
            CXX=str(cxx),
            PAGERMAID_PYTHON=str(runtime / "Scripts/python.exe"),
            PAGERMAID_SOURCE_DIR=str(source),
            PIP_NO_INDEX="1",
            PIP_DISABLE_PIP_VERSION_CHECK="1",
            UV_OFFLINE="true",
            PYTHONDONTWRITEBYTECODE="1",
        )
        for args, expected in [
            (["--rollback"], b"mapped image rollback passed"),
            ([], b"live update and second launch passed"),
        ]:
            result = subprocess.run(
                [instance / self.name, *args],
                cwd=self.folder,
                env=env,
                capture_output=True,
                timeout=180,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn(expected, result.stdout)
        current = build.read_manifest(instance)
        for name in (self.name, Path(native_build.extension_name())):
            self.assertNotEqual(previous[name], current[name])
            self.assertEqual(current[name], native_build.digest(instance / name))
        self.assertFalse(list(instance.rglob("*~RF*.TMP")))
        self.assertEqual(build.build(instance, source, cxx=cxx)[1:], (0, 0))
        self.assertEqual(
            list(instance.glob(".pagermaid-retired-*")), [local_file.parent]
        )
        self.assertEqual(local_file.read_text(), "user file")
        self.assertEqual(state.read_text(), "disposable instance bytes")


if __name__ == "__main__":
    unittest.main()
