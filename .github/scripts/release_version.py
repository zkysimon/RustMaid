"""Plan reproducible release numbers and check both archives against the plan."""
import argparse
import json
from pathlib import Path
import re
import subprocess
import tarfile

NUMBER = r"(?:0|[1-9][0-9]*)"
IDENT = rf"(?:{NUMBER}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
SEMVER = re.compile(
    rf"({NUMBER})\.({NUMBER})\.({NUMBER})(?:-({IDENT}(?:\.{IDENT})*))?"
    r"(\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
)


def checked_version(version):
    # The updater accepts at most 100 characters including the v prefix.
    match = SEMVER.fullmatch(version) if isinstance(version, str) and len(version) <= 99 else None
    if not match:
        raise ValueError(f"invalid release version: {version!r}")
    return match


def git(*args):
    return subprocess.check_output(["git", *args], text=True, encoding="utf-8").strip()


def workspace_version(commit):
    # Only the planning job needs Python 3.11+. Archive verification also runs on 3.10.
    import tomllib

    manifest = tomllib.loads(git("show", f"{commit}:Cargo.toml"))
    return manifest.get("workspace", {}).get("package", {}).get("version")


def numbered_version(base, distance):
    major, minor, patch, prerelease, metadata = checked_version(base).groups()
    if prerelease:
        parts = prerelease.split(".")
        if distance:
            if parts[-1].isdigit():
                parts[-1] = str(int(parts[-1]) + distance)
            else:
                parts.append(str(distance))
        suffix = ".".join(parts)
    else:
        # The stable tag belongs to the explicitly requested release.
        patch = str(int(patch) + 1)
        suffix = f"dev.{distance + 1}"
    version = f"{major}.{minor}.{patch}-{suffix}{metadata or ''}"
    checked_version(version)
    return version


def code_paths():
    workflow = Path(__file__).resolve().parents[1] / "workflows/build.yml"
    _, marker, value = workflow.read_text(encoding="utf-8").partition("paths: &code_paths")
    if not marker:
        raise ValueError("missing code path filter in build.yml")
    patterns, _ = json.JSONDecoder().raw_decode(value.lstrip())
    return [":(top,glob,exclude)" + p[1:] if p.startswith("!") else ":(top,glob)" + p
            for p in patterns]


def main_version(commit):
    if git("rev-parse", "--is-shallow-repository") != "false":
        raise ValueError("main release numbering requires full first-parent history")
    base = workspace_version(commit)
    anchor = commit
    # Only manifest-changing commits can start a new series. An edit to another
    # manifest field or a merge's side-branch history must not reset the number.
    for revision in git("rev-list", "--first-parent", commit, "--", "Cargo.toml").splitlines():
        if workspace_version(revision) != base:
            break
        anchor = revision
    # Non-code edits and explicitly skipped maintenance do not consume a number.
    parents = git("show", "-s", "--format=%P", anchor).split()
    history = f"{parents[0]}..{commit}" if parents else commit
    count = int(git("rev-list", "--first-parent", "--count", "--fixed-strings",
                    "--invert-grep", "--grep=[skip ci]", history, "--", *code_paths()))
    # The first code build uses the declared number, even when the manifest
    # started the series in an earlier configuration-only commit.
    return numbered_version(base, max(0, count - 1))


def planned_version(commit, ref_type, ref_name):
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("invalid build commit")
    if ref_type == "branch" and ref_name == "main":
        return main_version(commit)
    base = workspace_version(commit)
    checked_version(base)
    if ref_type == "tag":
        if ref_name == f"v{base}":
            return base
        # A rebuild of an automatically allocated tag uses its original number.
        if ref_name == f"v{main_version(commit)}":
            return ref_name[1:]
        raise ValueError("release tag disagrees with the package version at this commit")
    if ref_type != "branch":
        raise ValueError("unsupported build ref type")
    return base


def verified_title(version, commit, target, ref_type, ref_name, core, legacy):
    checked_version(version)
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("invalid build commit")
    for kind, archive, path in (("core", core, "./RELEASE-INFO.json"),
                                ("legacy", legacy, "./legacy/RELEASE-INFO.json")):
        with tarfile.open(archive, "r:gz") as tar:
            matches = [member for member in tar.getmembers() if member.name == path]
            if len(matches) != 1 or not matches[0].isfile() or not 0 < matches[0].size <= 65536:
                raise ValueError(f"invalid {kind} release metadata member")
            data = json.load(tar.extractfile(matches[0]))
        expected = {"schema": 1, "repository": "zkysimon/RustMaid", "commit": commit,
                    "target": target, "version": version, "flavor": kind}
        if any(data.get(k) != v for k, v in expected.items()):
            raise ValueError(f"{kind} metadata disagrees with the release version, commit or target")
    if ref_type == "tag" and ref_name != f"v{version}":
        raise ValueError("release tag must equal v plus the package version")
    if ref_type not in ("branch", "tag"):
        raise ValueError("unsupported build ref type")
    return f"RustMaid v{version}"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    plan = commands.add_parser("plan")
    for arg in ("commit", "ref_type", "ref_name"):
        plan.add_argument(arg)
    verify = commands.add_parser("verify")
    for arg in ("version", "commit", "target", "ref_type", "ref_name", "core", "legacy"):
        verify.add_argument(arg)
    args = vars(parser.parse_args())
    if args.pop("command") == "plan":
        print(planned_version(**args))
    else:
        print(verified_title(**args))
