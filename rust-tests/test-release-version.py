"""Fast stdlib-only checks for release identity (runs before publishing either Linux target)."""
import importlib.util
import io
import hashlib
import json
import os
import subprocess
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch


root = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("release_version", root / ".github/scripts/release_version.py")
helper = importlib.util.module_from_spec(spec)
spec.loader.exec_module(helper)
docker_spec = importlib.util.spec_from_file_location("docker_release", root / ".github/docker/release.py")
docker = importlib.util.module_from_spec(docker_spec)
docker_spec.loader.exec_module(docker)
SHA = "a" * 40
VERSION = "2.0.0-alpha.2"
TARGET = "x86_64-unknown-linux-gnu"


class Identity(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.core = self.archive("core")
        self.legacy = self.archive("legacy")

    def archive(self, kind, *, version=VERSION, commit=SHA, target=TARGET, repo="zkysimon/RustMaid",
                repeats=1, member_kind=tarfile.REGTYPE):
        name = "./RELEASE-INFO.json" if kind == "core" else "./legacy/RELEASE-INFO.json"
        raw = json.dumps(dict(schema=1, version=version, commit=commit, target=target,
                              repository=repo, flavor=kind)).encode()
        path = self.dir / (kind + ".tgz")
        with tarfile.open(path, "w:gz") as tar:
            for _ in range(repeats):
                obj = tarfile.TarInfo(name)
                obj.type = member_kind
                if obj.isfile():
                    obj.size = len(raw)
                    tar.addfile(obj, io.BytesIO(raw))
                else:
                    obj.linkname = "elsewhere"
                    tar.addfile(obj)
        return path

    def title(self, version=VERSION, sha=SHA, typ="branch", ref="main", core=None, legacy=None):
        bundle = self.dir / "unified.tar.gz"
        with tarfile.open(bundle, "w:gz") as out:
            for part in (core or self.core, legacy or self.legacy):
                with tarfile.open(part) as src:
                    for entry in src:
                        out.addfile(entry, src.extractfile(entry) if entry.isfile() else None)
        return helper.verified_title(version, sha, TARGET, typ, ref, bundle)

    def test_branch_title_is_the_verified_version(self):
        self.assertEqual(self.title(), "RustMaid v" + VERSION)
        with self.assertRaises(ValueError):
            self.title(sha="b" * 40)

    def test_explicit_version_tag_must_match_manifest(self):
        self.assertEqual(self.title(typ="tag", ref="v" + VERSION), "RustMaid v" + VERSION)
        with self.assertRaises(ValueError):
            self.title(typ="tag", ref="v2.0.0")

    def test_cross_flavor_metadata_or_untrusted_inputs_fail(self):
        for change in (dict(version="2.0.0-alpha.1"), dict(commit="b" * 40),
                       dict(repo="example/RustMaid"), dict(target="other"), dict(repeats=0),
                       dict(repeats=2), dict(member_kind=tarfile.SYMTYPE)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.title(legacy=self.archive("legacy", **change))
        for version in ("", "2.0", "2.0.0-alpha.02", "2.0.0\nname=other"):
            with self.subTest(version=version), self.assertRaises(ValueError):
                self.title(version=version)

    def test_stable_and_semver_build_metadata(self):
        for version in ("2.0.1", "2.0.1+linux.3", "2.0.1-rc.3+linux.3"):
            result = self.title(version=version, core=self.archive("core", version=version),
                                legacy=self.archive("legacy", version=version))
            self.assertIn("v" + version, result)


class ImageContext(unittest.TestCase):
    def test_only_selected_arch_is_downloaded_and_old_overlay_is_not_selected(self):
        # Keep both checksums in the real release order. The amd64 input must
        # not be overwritten by the name on the last line of SHA256SUMS.
        with tempfile.TemporaryDirectory() as temp:
            work = Path(temp)
            by_arch = {"amd64": TARGET, "arm64": "aarch64-unknown-linux-gnu"}
            sums, bodies = {}, {}
            for arch, triple in by_arch.items():
                name = f"rustmaid-linux-{arch}.tar.gz"
                tarpath = work / name
                with tarfile.open(tarpath, "w:gz") as tar:
                    for component, manifest in (("core", "./RELEASE-INFO.json"), ("legacy", "./legacy/RELEASE-INFO.json")):
                        data = json.dumps(dict(schema=1, version=VERSION, commit=SHA, target=triple,
                                               repository="zkysimon/RustMaid", flavor=component)).encode()
                        member = tarfile.TarInfo(manifest)
                        member.size = len(data)
                        tar.addfile(member, io.BytesIO(data))
                    for exe in ("rustmaid", "pagermaid-legacy-host"):
                        member = tarfile.TarInfo("./bin/" + exe)
                        member.mode = 0o755
                        member.size = len(arch)
                        tar.addfile(member, io.BytesIO(arch.encode()))
                bodies[name] = tarpath.read_bytes()
                sums[name] = hashlib.sha256(bodies[name]).hexdigest()
            bodies["SHA256SUMS"] = "".join(f"{d}  {n}\n" for n, d in sums.items()).encode()
            assets = [{"name": n, "state": "uploaded", "digest": "sha256:" + hashlib.sha256(data).hexdigest()}
                      for n, data in bodies.items()]

            for arch, triple in by_arch.items():
                name = f"rustmaid-linux-{arch}.tar.gz"
                def download(argv, check):
                    self.assertTrue(check)
                    self.assertEqual([argv[i+1] for i, arg in enumerate(argv) if arg == "--pattern"], ["SHA256SUMS", name])
                    dest = Path(argv[argv.index("--dir")+1])
                    for asset in ("SHA256SUMS", name):
                        (dest / asset).write_bytes(bodies[asset])
                context = work / arch
                with patch.dict(os.environ, GITHUB_REPOSITORY="zkysimon/RustMaid"), \
                     patch.object(docker, "api", return_value={"assets": assets}), patch("subprocess.run", side_effect=download):
                    docker.prepare("v" + VERSION, SHA, triple, context)
                self.assertEqual((context/"scope").read_text(), f"{SHA}-legacy-{triple}\n")
                self.assertEqual((context/"release/bin/rustmaid").read_text(), arch)
                self.assertEqual((context/"release/bin/pagermaid-legacy-host").read_text(), arch)

    def test_historical_split_release_is_not_rebuilt(self):
        with tempfile.TemporaryDirectory() as temp:
            event = Path(temp)/"event"
            event.write_text(json.dumps({"inputs": {"release_tag": "v" + VERSION}}))
            old = {"tag_name": "v" + VERSION, "draft": False, "assets": [{"name": "SHA256SUMS"},
                   {"name": "rustmaid-core-" + TARGET + ".tar.gz"}, {"name": "rustmaid-legacy-" + TARGET + ".tar.gz"}]}
            with patch.dict(os.environ, GITHUB_EVENT_PATH=str(event)), patch.object(docker, "api", return_value=old), \
                 self.assertRaisesRegex(SystemExit, "Historical/split release"):
                docker.resolve()


class MainReleases(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(tmp.name)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "Release tests")
        self.git("config", "user.email", "release@example.invalid")
        self.git("config", "commit.gpgSign", "false")

    def git(self, *args):
        return subprocess.check_output(["git", *args], text=True).strip()

    def commit(self, version=None, file="product.rs", message="fixture"):
        if file:
            with Path(file).open("a") as stream:
                stream.write("change\n")
        if version:
            Path("Cargo.toml").write_text(f'[workspace.package]\nversion = "{version}"\n')
        self.git("add", "--all")
        self.git("commit", "-q", "-m", message)
        return self.git("rev-parse", "HEAD")

    def test_numbering_is_a_function_of_the_commit(self):
        first = self.commit("2.0.0-alpha.3")
        with Path("Cargo.toml").open("a") as manifest:
            manifest.write('edition = "2021"\n')
        second = self.commit()
        self.git("switch", "-q", "-c", "feature")
        self.commit()
        self.commit()
        self.git("switch", "-q", "main")
        self.git("merge", "-q", "--no-ff", "-m", "Merge feature", "feature")
        merge = self.git("rev-parse", "HEAD")
        for sha, expected in [(first, "2.0.0-alpha.3"), (second, "2.0.0-alpha.4"), (merge, "2.0.0-alpha.5")]:
            self.assertEqual(helper.planned_version(sha, "branch", "main"), expected)
            self.assertEqual(helper.planned_version(sha, "tag", "v" + expected), expected)
        with self.assertRaises(ValueError):
            helper.planned_version(second, "tag", "v2.0.0-alpha.5")
        beta = self.commit("2.0.0-beta.1")
        self.assertEqual(helper.main_version(beta), "2.0.0-beta.1")
        self.assertEqual(helper.main_version(first), "2.0.0-alpha.3")

    def test_docs_and_skipped_maintenance_do_not_consume_a_release_number(self):
        self.commit("2.0.0-alpha.3")
        Path("docs").mkdir()
        for file in ("README.md", "docs/example.py", "LICENSE", "logo.png", "settings.yml", "Cargo.lock"):
            self.assertEqual(helper.main_version(self.commit(file=file)), "2.0.0-alpha.3")
        self.assertEqual(helper.main_version(self.commit(file="ci.py", message="metadata [skip ci]")),
                         "2.0.0-alpha.3")
        Path("README.md").write_text("updated docs with code")
        self.assertEqual(helper.main_version(self.commit()), "2.0.0-alpha.4")
        self.commit("2.0.0-beta.1", file=None)
        self.assertEqual(helper.main_version(self.commit()), "2.0.0-beta.1")

    def test_stable_tags_and_prerelease_metadata(self):
        sha = self.commit("2.0.0")
        self.assertEqual(helper.planned_version(sha, "tag", "v2.0.0"), "2.0.0")
        self.assertEqual(helper.main_version(sha), "2.0.1-dev.1")
        self.assertEqual(helper.numbered_version("2.0.0-rc+ci", 1), "2.0.0-rc.1+ci")
        self.assertEqual(helper.numbered_version("2.0.0-rc.9", 1), "2.0.0-rc.10")

    def test_completed_build_resolves_the_published_tag_for_its_commit(self):
        first = self.commit("2.0.0-alpha.3")
        second = self.commit()
        for commit, tag in ((first, "build-" + first[:12]), (second, "v2.0.0-alpha.4")):
            self.git("tag", tag, commit)
            event = {"workflow_run": {"conclusion": "success", "path": ".github/workflows/build.yml",
                                      "event": "push", "head_repository": {"full_name": "owner/RustMaid"},
                                      "head_branch": "main", "head_sha": commit}}
            Path("event.json").write_text(json.dumps(event))
            output = Path("output")
            output.write_text("")
            responses = {f"releases/tags/{tag}": {"tag_name": tag, "draft": False, "html_url": tag, "assets": [{"name": n} for n in ("SHA256SUMS", "rustmaid-linux-amd64.tar.gz", "rustmaid-linux-arm64.tar.gz")]},
                         f"git/ref/tags/{tag}": {"object": {"type": "commit", "sha": commit}}}
            with patch.dict(os.environ, GITHUB_EVENT_PATH="event.json", GITHUB_OUTPUT=str(output),
                            GITHUB_REPOSITORY="owner/RustMaid"), patch.object(docker, "api", side_effect=responses.__getitem__):
                docker.resolve()
                self.assertEqual(output.read_text().splitlines(), [
                    "tag=" + tag, "commit=" + commit, "image=ghcr.io/owner/rustmaid",
                ])
                responses[f"git/ref/tags/{tag}"]["object"]["sha"] = "f" * 40
                with self.assertRaisesRegex(SystemExit, "different build"):
                    docker.resolve()

    def test_image_channels_follow_main_even_when_an_older_build_finishes_late(self):
        old = self.commit("2.0.0-alpha.2")
        legacy_tag = "build-" + old[:12]
        first = self.commit("2.0.0-alpha.3")
        second = self.commit()
        self.git("switch", "-q", "-c", "maintenance", old)
        maintenance = self.commit("1.9.9")
        self.git("switch", "-q", "main")

        def release(sha, tag, draft=False):
            return {"target_commitish": sha, "tag_name": tag, "draft": draft}

        rows = [release(old, legacy_tag), release(maintenance, "v1.9.9")]
        self.assertIsNone(docker.newest_main_tag(rows[1:]))
        self.assertEqual(docker.newest_main_tag(rows), legacy_tag)
        rows.insert(0, release(first, "v2.0.0-alpha.3"))
        rows.append(release(second, "v2.0.0-alpha.4", draft=True))
        self.assertEqual(docker.newest_main_tag(rows), "v2.0.0-alpha.3")
        rows[-1]["draft"] = False
        self.assertEqual(docker.newest_main_tag(reversed(rows)), "v2.0.0-alpha.4")


if __name__ == "__main__":
    unittest.main()
