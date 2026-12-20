"""Deployment checks that run without Docker, a package index or Telegram."""

import asyncio
import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import yaml

ROOT = Path(__file__).resolve().parents[2]


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# Load the updater without starting the application or creating account files.
packages = load_module("deploy_packages", "pagermaid/utils/_package.py")
with patch.dict(sys.modules, {"pagermaid.utils._package": packages}):
    evaluation = load_module("deploy_eval", "pagermaid/utils/_eval.py")
    with patch.dict(sys.modules, {"pagermaid.utils._eval": evaluation}):
        updater = load_module("deploy_update", "pagermaid/common/update.py")


def put(root, name, text):
    target = root / name
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text, encoding="utf-8")
    return target


def bash():
    if os.name != "nt":
        return shutil.which("bash")
    git = shutil.which("git")
    if git:
        path = Path(git).resolve().parents[1] / "bin/bash.exe"
        if path.is_file():
            return str(path)
    return None


class DeploymentTests(unittest.TestCase):
    def test_sdk_pins_and_optional_redis(self):
        lines = [
            line
            for line in (ROOT / "requirements.txt").read_text().splitlines()
            if line and not line.startswith("#")
        ]
        self.assertEqual(len(lines), len(set(lines)))
        self.assertTrue(
            {
                "pyrogram @ git+https://github.com/TeamPGM/pyrogram@1.5.14",
                "telethon @ git+https://github.com/TeamPGM/Telethon@1.5.0",
                "amis-python @ git+https://github.com/TeamPGM/amis-python@5ba7aac5b793f471e6818aefe21107a1b2088e8c",
            }.issubset(lines)
        )
        self.assertFalse(any(line.startswith("redis=") for line in lines))
        optional = (ROOT / "requirements-legacy-redis.txt").read_text().splitlines()
        self.assertEqual(
            [line for line in optional if line and not line.startswith("#")],
            ["redis==7.4.1"],
        )

    @unittest.skipIf(
        sys.version_info < (3, 11), "stdlib TOML reader requires Python 3.11+"
    )
    def test_uv_and_pip_resolve_one_project(self):
        import tomllib

        project = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))
        packages = tomllib.loads((ROOT / "uv.lock").read_text(encoding="utf-8"))[
            "package"
        ]
        self.assertFalse(project["tool"]["uv"]["package"])
        self.assertEqual(
            [
                (p["name"], p["version"])
                for p in packages
                if p["source"].get("virtual") == "."
            ],
            [(project["project"]["name"].lower(), project["project"]["version"])],
        )
        self.assertEqual(
            project["project"]["optional-dependencies"]["legacy-redis"],
            ["redis==7.4.1"],
        )
        self.assertEqual(
            {line for line in project["project"]["dependencies"] if " @ git+" in line},
            {
                line
                for line in (ROOT / "requirements.txt").read_text().splitlines()
                if " @ git+" in line
            },
        )
        pip_pins = set()
        for filename in ("requirements.txt", "requirements-legacy-redis.txt"):
            for line in (ROOT / filename).read_text().splitlines():
                name, equal, version = line.partition(";")[0].strip().partition("==")
                if equal:
                    pip_pins.add((name, version))
        self.assertEqual(
            {(p["name"], p["version"]) for p in packages if "registry" in p["source"]},
            pip_pins,
        )
        self.assertEqual(
            {
                p["name"]: p["source"]["git"].split("#")[-1]
                for p in packages
                if "git" in p["source"]
            },
            {
                "amis-python": "5ba7aac5b793f471e6818aefe21107a1b2088e8c",
                "pyrogram": "cdd0860a0db19e9aa14af754a33ed110c5c3f97e",
                "telethon": "e0143b4d8750b67da638b1f3a55881477ddeed9d",
            },
        )

    def test_compose_build_context_and_persistent_mounts(self):
        services = yaml.safe_load((ROOT / "docker-compose.gen.yml").read_bytes())[
            "services"
        ]
        self.assertEqual(set(services), {"pagermaid"})
        service = services["pagermaid"]
        for name in ("Dockerfile", "Dockerfile.alpine"):
            with self.subTest(recipe=name):
                recipe = (ROOT / name).read_text(encoding="utf-8")
                self.assertIn("COPY pyproject.toml uv.lock", recipe)
                self.assertIn("uv sync --locked", recipe)
                self.assertIn("python build.py --output /opt/pagermaid-release", recipe)
                self.assertRegex(
                    recipe, r"(?m)^COPY --from=dependencies .* /opt/pagermaid-release/ "
                )
                self.assertNotIn("git clone", recipe)
        self.assertNotIn("image", service)
        self.assertEqual(service["build"]["context"], ".")
        self.assertIn("STRING_SESSION", service["environment"])
        self.assertEqual(
            set(service["volumes"]),
            {
                "./data:/pagermaid/workdir/data",
                "./plugins:/pagermaid/workdir/plugins",
            },
        )
        override = yaml.safe_load((ROOT / "docker-compose.update.yml").read_bytes())[
            "services"
        ]["pagermaid"]
        (mount,) = override["volumes"]
        self.assertEqual(
            mount["target"], override["environment"]["PAGERMAID_SOURCE_DIR"]
        )
        self.assertFalse(mount["bind"]["create_host_path"])
        allow = set((ROOT / ".dockerignore").read_text().splitlines())
        self.assertTrue(
            {
                "!build.py",
                "!pyproject.toml",
                "!uv.lock",
                "!native/**",
                "!tools/**",
                "!pagermaid_compat/**",
                "!NOTICE.md",
                "!LICENSE",
                "!LICENSES/**",
                "!languages/built-in/**",
                "**/*.pyd",
                "**/*.so",
            }.issubset(allow)
        )

    @unittest.skipUnless(bash(), "Bash is required for deployment scripts")
    def test_entrypoint_preserves_state_and_executes_module(self):
        for script in (ROOT / "utils").glob("*.sh"):
            subprocess.run([bash(), "-n", str(script)], check=True)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "source archive"
            shutil.copytree(ROOT / "utils", root / "utils")
            shutil.copyfile(ROOT / "config.gen.yml", root / "config.gen.yml")
            put(root, "requirements.txt", "")
            put(root, "build.py", "")
            put(root, "pagermaid/__init__.py", "")
            put(
                root,
                "pagermaid/__main__.py",
                'import os, sys\nassert os.environ["STRING_SESSION"] == "fixture"\n'
                'assert sys.argv[1:] == ["one argument"]\nsys.exit(23)\n',
            )
            config = put(root, "config.yml", "custom: true")
            session = put(root, "data/pagermaid.session", "fixture session")
            plugin = put(root, "plugins/local.py", "# fixture")
            env = dict(
                os.environ, PAGERMAID_PYTHON=sys.executable, STRING_SESSION="fixture"
            )
            env.pop("PYTHONPATH", None)
            result = subprocess.run(
                [bash(), str(root / "utils/docker-config.sh"), "one argument"],
                cwd=root.parent,
                env=env,
                input=b"",
                check=False,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 23, result.stderr)
            self.assertFalse((root / "data/config.yml").exists())
            self.assertEqual(
                [p.read_text() for p in (config, session, plugin)],
                ["custom: true", "fixture session", "# fixture"],
            )


class UpdateTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.base = Path(temporary.name).resolve()
        self.source = self.base / "source tree"
        self.checkout = self.base / "working copy"
        env = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith("GIT_") and key != "PAGERMAID_SOURCE_DIR"
        }
        env.update(
            GIT_ALLOW_PROTOCOL="file",
            GIT_CONFIG_GLOBAL=os.devnull,
            GIT_CONFIG_NOSYSTEM="1",
        )
        environment = patch.dict(os.environ, env, clear=True)
        environment.start()
        self.addCleanup(environment.stop)

        for name in updater._UPSTREAM_MARKERS:
            put(self.source, name, "")
        put(
            self.source,
            "build.py",
            "import json, sys\nfrom pathlib import Path\n"
            'Path("compiled.json").write_text(json.dumps([sys.executable, *sys.argv[1:]]))\n',
        )
        installer = patch.object(
            updater,
            "package_install_command",
            return_value=[
                sys.executable,
                "-c",
                'from pathlib import Path; Path("installed").touch()',
            ],
        )
        self.install = installer.start()
        self.addCleanup(installer.stop)

    def managed_release(self, release):
        files = {}
        for name in updater._SOURCE_MARKERS:
            contents = (self.source / name).read_text(encoding="utf-8")
            path = put(release, name, contents)
            files[name] = hashlib.sha256(path.read_bytes()).hexdigest()
        put(
            release,
            updater._MANIFEST,
            json.dumps({"format": 2, "product": "PagerMaid", "files": files}),
        )

    def update(self, release, force=False):
        with patch.object(
            updater, "__file__", str(release / "pagermaid/common/update.py")
        ):
            asyncio.run(updater.update(force))

    def test_source_archive_recompiles_and_installs_in_current_interpreter(self):
        self.update(self.source)
        self.assertEqual(
            json.loads((self.source / "compiled.json").read_text()),
            [sys.executable, "--native-only"],
        )
        self.assertTrue((self.source / "installed").exists())
        self.install.assert_called_once_with(
            ["--upgrade", "-r", "requirements.txt"], sys.executable
        )

    def test_managed_update_uses_output_and_rejects_wrong_manifest_before_build(self):
        for release in (self.source / "build/PagerMaid", self.base / "managed release"):
            with self.subTest(release=release):
                self.managed_release(release)
                env = (
                    {}
                    if release.is_relative_to(self.source)
                    else {"PAGERMAID_SOURCE_DIR": str(self.source)}
                )
                with patch.dict(os.environ, env):
                    self.update(release, force=True)
                    self.assertEqual(
                        json.loads((self.source / "compiled.json").read_text()),
                        [sys.executable, "--output", str(release), "--force"],
                    )
                    self.assertTrue((release / "installed").is_file())
                    manifest = release / updater._MANIFEST
                    data = json.loads(manifest.read_text())
                    data["format"] = 1
                    manifest.write_text(json.dumps(data))
                    with self.assertRaisesRegex(RuntimeError, "manifest"):
                        self.update(release, force=True)

    def git(self, directory, *args):
        return subprocess.check_output(
            [
                "git",
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                *args,
            ],
            cwd=directory,
            text=True,
            stderr=subprocess.PIPE,
        ).strip()

    def commit(self, text):
        self.git(self.source, "add", ".")
        self.git(self.source, "commit", "-m", text)

    def clone_source(self):
        self.git(self.source, "init", "-b", "stable")
        self.commit("baseline")
        self.git(self.base, "clone", str(self.source), str(self.checkout))

    @unittest.skipUnless(shutil.which("git"), "Git is required")
    def test_force_refuses_upstream_without_unified_native_sources(self):
        self.clone_source()
        before = self.git(self.checkout, "rev-parse", "HEAD")
        (self.source / "native/router.cpp").unlink()
        self.commit("missing native source")
        with self.assertRaisesRegex(RuntimeError, "upstream"):
            self.update(self.checkout, force=True)
        self.assertEqual(self.git(self.checkout, "rev-parse", "HEAD"), before)
        self.install.assert_not_called()

    @unittest.skipUnless(shutil.which("git"), "Git is required")
    def test_tracking_branch_updates_and_force_preserves_unowned_files(self):
        self.clone_source()
        put(self.source, "requirements.txt", "# revision two")
        self.commit("version two")
        self.update(self.checkout)
        before = self.git(self.checkout, "rev-parse", "HEAD")
        self.assertEqual(before, self.git(self.source, "rev-parse", "HEAD"))
        for name in ("operator.txt", "data/pagermaid.session"):
            with self.subTest(name=name):
                local = put(self.checkout, name, "keep")
                incoming = put(self.source, name, "incoming")
                self.commit("remote collision")
                with self.assertRaisesRegex(RuntimeError, "untracked|instance state"):
                    self.update(self.checkout, force=True)
                self.assertEqual(local.read_text(), "keep")
                self.assertEqual(self.git(self.checkout, "rev-parse", "HEAD"), before)
                incoming.unlink()
                self.commit("remove collision")


if __name__ == "__main__":
    unittest.main()
