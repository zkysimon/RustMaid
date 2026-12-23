"""Fast stdlib-only checks for release identity (runs before publishing either Linux target)."""
import importlib.util
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest


root = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("release_version", root / ".github/scripts/release_version.py")
helper = importlib.util.module_from_spec(spec)
spec.loader.exec_module(helper)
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
        return helper.verified_title(version, sha, TARGET, typ, ref, core or self.core, legacy or self.legacy)

    def test_same_commit_is_stable_different_builds_are_distinct(self):
        title = self.title()
        self.assertEqual(title, "RustMaid v2.0.0-alpha.2 (aaaaaaaaaaaa)")
        self.assertEqual(title, self.title())
        other = "b" * 40
        self.assertNotEqual(title, self.title(sha=other, core=self.archive("core", commit=other),
                                              legacy=self.archive("legacy", commit=other)))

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


if __name__ == "__main__":
    unittest.main()
