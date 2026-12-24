"""Resolve a published RustMaid tag and stage its verified Linux archives for Docker."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from release_version import git, main_version

RELEASE_TAG = re.compile(r"build-[0-9a-f]{12}|v[0-9][0-9A-Za-z.+_-]{0,98}")


def repository():
    return os.environ["GITHUB_REPOSITORY"]


def api(endpoint):
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{repository()}/{endpoint}"]))


def main_tag(commit, tags):
    # Older runs produced a commit tag. Explicit maintenance releases can also
    # point at this commit; only its canonical main tag follows the channel.
    if any(tag.startswith("v") for tag in tags):
        numbered = "v" + main_version(commit)
        if numbered in tags:
            return numbered
    historical = f"build-{commit[:12]}"
    return historical if historical in tags else None


def newest_main_tag(releases):
    by_commit = {}
    for release in releases:
        if release["draft"]:
            continue
        tag = release["tag_name"]
        if not RELEASE_TAG.fullmatch(tag):
            continue
        commit = release["target_commitish"]
        if not re.fullmatch(r"[0-9a-f]{40}", commit):
            commit = git("rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}")
        by_commit.setdefault(commit, set()).add(tag)
    # Publish jobs check out main after acquiring the channel lock. A delayed
    # release of an older commit cannot move a channel back along main.
    for commit in git("rev-list", "--first-parent", "HEAD").splitlines():
        if commit in by_commit:
            tag = main_tag(commit, by_commit[commit])
            if tag:
                return tag
    return None  # A repository may have only explicitly tagged releases.


def resolve():
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
    run = event.get("workflow_run")
    if run:
        if (run["conclusion"] != "success" or run["path"] != ".github/workflows/build.yml"
                or run["event"] not in ("push", "workflow_dispatch")
                or run["head_repository"]["full_name"] != repository()):
            raise SystemExit("Expected a successful release build from this repository")
        branch = run["head_branch"]
        commit = run["head_sha"]
        if not re.fullmatch(r"[0-9a-f]{40}", commit):
            raise SystemExit("Invalid workflow commit")
        tag = branch
        if branch == "main":
            tag = main_tag(commit, git("tag", "--points-at", commit).splitlines())
            if not tag:
                raise SystemExit(f"No release tag for main commit {commit}")
    else:
        tag = event["inputs"]["release_tag"]
    if not RELEASE_TAG.fullmatch(tag):
        raise SystemExit("Select a build-<commit> or v<version> release tag")
    release = api(f"releases/tags/{tag}")
    if release["draft"] or release["tag_name"] != tag:
        raise SystemExit("Expected a published GitHub release")
    # Never rebuild the historical two-flavor tags with a new image recipe.
    names = {a["name"] for a in release.get("assets", [])}
    if not {"SHA256SUMS", "rustmaid-linux-amd64.tar.gz", "rustmaid-linux-arm64.tar.gz"} <= names:
        raise SystemExit("Historical/split release: its pinned images are not republished by this workflow")
    obj = api(f"git/ref/tags/{tag}")["object"]
    while obj["type"] == "tag":
        obj = api("git/tags/" + obj["sha"])["object"]
    commit = obj["sha"]
    if obj["type"] != "commit" or not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise SystemExit("Release tag does not identify a commit")
    if (run and commit != run["head_sha"]) or (tag.startswith("build-") and tag != f"build-{commit[:12]}"):
        raise SystemExit("Release tag points to a different build")
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf8") as output:
        print(f"tag={tag}", f"commit={commit}", f"image=ghcr.io/{repository().lower()}", sep="\n", file=output)
    print(f"Using {release['html_url']} at {commit}")


def prepare(tag, commit, target, context):
    arch = {"x86_64-unknown-linux-gnu": "amd64", "aarch64-unknown-linux-gnu": "arm64"}[target]
    name = f"rustmaid-linux-{arch}.tar.gz"
    release = api(f"releases/tags/{tag}")
    assets = {a["name"]: a for a in release["assets"]}
    context = Path(context)
    context.mkdir()
    with tempfile.TemporaryDirectory() as tmp:
        download = Path(tmp)
        command = ["gh", "release", "download", tag, "--repo", repository(), "--dir", tmp]
        for asset_name in ("SHA256SUMS", name):
            command.extend(["--pattern", asset_name])
        subprocess.run(command, check=True)
        sums = {}
        for line in (download / "SHA256SUMS").read_text("ascii").splitlines():
            digest, entry = line.split("  ")
            if entry in sums:
                raise ValueError("Duplicate release checksum")
            sums[entry] = digest
        for asset_name in ("SHA256SUMS", name):
            asset = assets[asset_name]
            with (download / asset_name).open("rb") as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
            if (asset["state"] != "uploaded" or asset["digest"] != "sha256:" + digest
                    or (asset_name != "SHA256SUMS" and sums.get(asset_name) != digest)):
                raise SystemExit(f"Release checksum mismatch for {asset_name}")
        dest = context / "release"
        dest.mkdir()
        seen = set()
        with tarfile.open(download / name, "r:gz") as archive:
            for member in archive:
                path = Path(member.name)
                if (not (member.isreg() or member.isdir()) or path.is_absolute()
                        or ".." in path.parts or path in seen):
                    raise SystemExit(f"Unexpected member in {name}: {member.name}")
                seen.add(path)
                archive.extract(member, dest, filter="data")
        if not all((dest / "bin" / exe).is_file() for exe in ("rustmaid", "pagermaid-legacy-host")):
            raise SystemExit("Combined release is missing an executable")
        for flavor in ("core", "legacy"):
            metadata = dest / ("legacy/RELEASE-INFO.json" if flavor == "legacy" else "RELEASE-INFO.json")
            info = json.loads(metadata.read_bytes())
            if (info["schema"], info["repository"].lower(), info["commit"], info["target"], info["flavor"]) != (
                    1, repository().lower(), commit, target, flavor):
                raise SystemExit(f"Release metadata mismatch for {name}")
            if tag.startswith("v") and tag != f"v{info['version']}":
                raise SystemExit(f"Archive version differs from release tag {tag}")
        # Match the existing supervisor's immutable base scope for a release with
        # both executables. A new commit cannot pick up an old image's overlay.
        (context / "scope").write_text(f"{commit}-legacy-{target}\n", encoding="ascii")
    shutil.copyfile("utils/docker-config.sh", context / "docker-config.sh")


if __name__ == "__main__":
    if sys.argv[1:] == ["resolve"]:
        resolve()
    elif sys.argv[1:] == ["newest-main"]:
        pages = json.loads(subprocess.check_output([
            "gh", "api", "--paginate", "--slurp", f"repos/{repository()}/releases?per_page=100",
        ]))
        print(newest_main_tag(release for page in pages for release in page) or "")
    elif sys.argv[1:2] == ["prepare"] and len(sys.argv) == 6:
        prepare(*sys.argv[2:])
    else:
        raise SystemExit("Usage: release.py resolve | newest-main | prepare TAG COMMIT TARGET CONTEXT")
