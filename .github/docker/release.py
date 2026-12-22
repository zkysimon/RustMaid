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

REPO = os.environ["GITHUB_REPOSITORY"]


def api(endpoint):
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{REPO}/{endpoint}"]))


def resolve():
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
    run = event.get("workflow_run")
    if run:
        if (run["conclusion"] != "success" or run["path"] != ".github/workflows/build.yml"
                or run["event"] not in ("push", "workflow_dispatch")
                or run["head_repository"]["full_name"] != REPO):
            raise SystemExit("Expected a successful release build from this repository")
        branch = run["head_branch"]
        tag = f"build-{run['head_sha'][:12]}" if branch == "main" else branch
    else:
        tag = event["inputs"]["release_tag"]
    if not re.fullmatch(r"build-[0-9a-f]{12}|v[0-9][a-zA-Z0-9.+_-]{0,96}", tag):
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
        print(f"tag={tag}", f"commit={commit}", f"image=ghcr.io/{REPO.lower()}", sep="\n", file=output)
    print(f"Using {release['html_url']} at {commit}")


def prepare(tag, commit, target, context):
    names = {"core": f"rustmaid-core-{target}.tar.gz", "legacy": f"rustmaid-legacy-{target}-py3.10.tar.gz"}
    release = api(f"releases/tags/{tag}")
    assets = {a["name"]: a for a in release["assets"]}
    context = Path(context)
    context.mkdir()
    with tempfile.TemporaryDirectory() as tmp:
        download = Path(tmp)
        command = ["gh", "release", "download", tag, "--repo", REPO, "--dir", tmp]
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
                    1, REPO.lower(), commit, target, flavor):
                raise SystemExit(f"Release metadata mismatch for {name}")
            # A fixed commit/flavor scope for in-container self-update; never use
            # a repository- or environment-supplied filesystem path at runtime.
            (context / (flavor + "-scope")).write_text(f"{commit}-{flavor}-{target}\n", encoding="ascii")
    shutil.copyfile("utils/docker-config.sh", context / "docker-config.sh")


if __name__ == "__main__":
    if sys.argv[1:] == ["resolve"]:
        resolve()
    elif sys.argv[1:2] == ["prepare"] and len(sys.argv) == 6:
        prepare(*sys.argv[2:])
    else:
        raise SystemExit("Usage: release.py resolve | prepare TAG COMMIT TARGET CONTEXT")
