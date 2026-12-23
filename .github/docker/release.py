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
    names = {"core": f"rustmaid-core-{target}.tar.gz", "legacy": f"rustmaid-legacy-{target}-py3.10.tar.gz"}
    release = api(f"releases/tags/{tag}")
    assets = {a["name"]: a for a in release["assets"]}
    context = Path(context)
    context.mkdir()
    with tempfile.TemporaryDirectory() as tmp:
        download = Path(tmp)
        command = ["gh", "release", "download", tag, "--repo", repository(), "--dir", tmp]
        for name in ("SHA256SUMS", *names.values()):
            command.extend(["--pattern", name])
        subprocess.run(command, check=True)
        sums = {}
        for line in (download / "SHA256SUMS").read_text("ascii").splitlines():
            digest, name = line.split("  ")
            if name in sums:
                raise ValueError("Duplicate release checksum")
            sums[name] = digest
        for name in ("SHA256SUMS", *names.values()):
            asset = assets[name]
            with (download / name).open("rb") as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
            if (asset["state"] != "uploaded" or asset["digest"] != "sha256:" + digest
                    or (name != "SHA256SUMS" and sums.get(name) != digest)):
                raise SystemExit(f"Release checksum mismatch for {name}")
        for flavor, name in names.items():
            dest = context / flavor
            dest.mkdir()
            with tarfile.open(download / name, "r:gz") as archive:
                for member in archive:
                    if not (member.isreg() or member.isdir()):
                        raise SystemExit(f"Unexpected member in {name}: {member.name}")
                    archive.extract(member, dest, filter="data")
            metadata = dest / ("legacy/RELEASE-INFO.json" if flavor == "legacy" else "RELEASE-INFO.json")
            info = json.loads(metadata.read_bytes())
            if (info["schema"], info["repository"].lower(), info["commit"], info["target"], info["flavor"]) != (
                    1, repository().lower(), commit, target, flavor):
                raise SystemExit(f"Release metadata mismatch for {name}")
            if tag.startswith("v") and tag != f"v{info['version']}":
                raise SystemExit(f"Archive version differs from release tag {tag}")
            # A fixed commit/flavor scope for in-container self-update; never use
            # a repository- or environment-supplied filesystem path at runtime.
            (context / (flavor + "-scope")).write_text(f"{commit}-{flavor}-{target}\n", encoding="ascii")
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
