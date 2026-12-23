"""Use the checked packages for the visible title; never change immutable tag or asset IDs."""
import argparse
import json
import re
import tarfile


def verified_title(version, commit, target, ref_type, ref_name, core, legacy):
    # Cargo already validates SemVer. Independently restrict what may be placed
    # into an Actions output or GitHub title, including numeric prerelease parts.
    number = r"(?:0|[1-9][0-9]*)"
    ident = rf"(?:{number}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    semver = rf"{number}\.{number}\.{number}(?:-{ident}(?:\.{ident})*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
    if not (len(version) <= 100 and re.fullmatch(semver, version) and re.fullmatch(r"[0-9a-f]{40}", commit)):
        raise ValueError("invalid package version or build commit")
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
            raise ValueError(f"{kind} metadata disagrees with this build or Cargo version")
    if ref_type == "tag":
        if ref_name != f"v{version}":
            raise ValueError("release tag must equal v plus the package version")
        return f"RustMaid v{version}"
    if ref_type != "branch":
        raise ValueError("unsupported build ref type")
    return f"RustMaid v{version} ({commit[:12]})"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("version", "commit", "target", "ref_type", "ref_name", "core", "legacy"):
        parser.add_argument(arg)
    print(verified_title(**vars(parser.parse_args())))
