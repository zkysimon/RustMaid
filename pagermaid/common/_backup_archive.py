"""Create and restore the gzip-compressed tar archives used by the backup command."""

import os
import posixpath
import shutil
import stat
import tarfile
from contextlib import suppress
from pathlib import Path, PurePosixPath, PureWindowsPath
from tempfile import NamedTemporaryFile, TemporaryDirectory

try:
    from ntpath import isreserved as _is_reserved
except ImportError:  # Python 3.10-3.12

    def _is_reserved(name):
        return PureWindowsPath(name).is_reserved()


_MEDIA = (".mp3", ".jpg", ".flac", ".ogg")


def _backup_member(member):
    path = PurePosixPath(member.name)
    if (
        path.parent == PurePosixPath("data")
        and not member.isdir()
        and any(extension in path.name for extension in _MEDIA)
    ):
        return None
    return member


def write_archive(
    output_filename,
    source_dirs,
    *,
    omit_media=False,
    member_filter=None,
    extra_files=(),
):
    def select(member):
        if omit_media and _backup_member(member) is None:
            return None
        return member_filter(member) if member_filter else member

    output = Path(output_filename)
    with NamedTemporaryFile(dir=output.parent, delete=False) as temporary:
        pending = Path(temporary.name)
    try:
        with tarfile.open(pending, "w:gz") as archive:
            for source in map(Path, source_dirs):
                archive.add(source, arcname=source.name, filter=select)
            for source, name in extra_files:
                archive.add(source, arcname=name, recursive=False)
        os.replace(pending, output)
    finally:
        pending.unlink(missing_ok=True)


def _relative_path(name, allowed_roots, root_files=()):
    path = PurePosixPath(name)
    if (
        path.is_absolute()
        or PureWindowsPath(name).is_absolute()
        or "\\" in name
        or ".." in path.parts
    ):
        raise ValueError("Archive member has an unsafe path")
    if os.name == "nt" and any(
        ":" in part or part.endswith((" ", ".")) or _is_reserved(part)
        for part in path.parts
    ):
        raise ValueError("Archive member has an unsafe filename")
    if (
        allowed_roots
        and path.parts
        and path.parts[0] not in allowed_roots
        and not (len(path.parts) == 1 and path.name in root_files)
    ):
        raise ValueError("Archive member is outside the backup directories")
    return Path(*path.parts)


def _link_target(relative, name, allowed_roots):
    link = PurePosixPath(name.replace("\\", "/"))
    if link.is_absolute() or PureWindowsPath(name).drive:
        raise ValueError("Expected a relative link to an archived entry")
    parent = PurePosixPath(relative.as_posix()).parent
    target = _relative_path(posixpath.normpath(str(parent / link)), allowed_roots)
    if not target.parts or relative.is_relative_to(target):
        raise ValueError("A link cannot refer to itself or its parent directory")
    return target


def _unpack(archive, staged, allowed_roots, *, root_files=()):
    links = {}
    for member in archive.getmembers():
        relative = _relative_path(member.name, allowed_roots, root_files)
        destination = staged / relative
        root_file = len(relative.parts) == 1 and relative.name in root_files
        if root_file and not member.isreg():
            raise ValueError("Expected a regular file at the legacy archive root")
        if member.isdir():
            destination.mkdir(parents=True, exist_ok=True)
            continue
        if not relative.parts or (
            allowed_roots and len(relative.parts) == 1 and not root_file
        ):
            raise ValueError("Expected a directory at the archive root")
        destination.parent.mkdir(parents=True, exist_ok=True)
        if member.issym():
            links[relative] = _link_target(relative, member.linkname, allowed_roots)
            continue
        if member.islnk():
            # Restore the contents of a regular hard-link target from this archive.
            _relative_path(member.linkname, allowed_roots)
            member = archive.getmember(member.linkname)
        if not member.isreg():
            raise ValueError("Expected a regular file, directory or bounded link")
        with archive.extractfile(member) as source, destination.open("wb") as target:
            shutil.copyfileobj(source, target)
        os.chmod(destination, member.mode & 0o777)
        os.utime(destination, (member.mtime, member.mtime))

    # At this point neither endpoint can be reached through an archived symlink.
    for relative, target in links.items():
        if (staged / relative).exists() or not (staged / target).exists():
            raise ValueError(
                "A symbolic link must point directly to an archived file or directory"
            )
    return links


def _temporary_sibling(target, scratch, reserved=None):
    if reserved is not None:
        os.close(os.open(reserved, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
        scratch.add(reserved)
        return reserved
    with NamedTemporaryFile(
        prefix=".pagermaid-restore-", dir=target.parent, delete=False
    ) as temp:
        path = Path(temp.name)
    scratch.add(path)
    return path


def _discard(path):
    try:
        path.unlink(missing_ok=True)
    except PermissionError:
        if os.name != "nt" or path.is_symlink():
            raise
        path.chmod(stat.S_IWRITE)
        path.unlink()


def _save_original(target, scratch, reserved=None):
    if not target.is_symlink() and not target.exists():
        return None
    previous = _temporary_sibling(target, scratch, reserved)
    if target.is_symlink():
        # Preserve just the link, even if its previous referent is absent.
        previous.unlink()
        attrs = getattr(target.lstat(), "st_file_attributes", 0)
        os.symlink(
            os.readlink(target),
            previous,
            target_is_directory=bool(attrs & stat.FILE_ATTRIBUTE_DIRECTORY),
        )
    else:
        shutil.copy2(target, previous)
    return previous


def _sync_directory(directory):
    if os.name != "nt":
        fd = os.open(directory, os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)


def _durable_replace(source, target):
    if os.name == "nt":
        import ctypes
        from ctypes import wintypes

        move = ctypes.WinDLL("kernel32", use_last_error=True).MoveFileExW
        move.argtypes = (wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD)
        move.restype = wintypes.BOOL
        # REPLACE_EXISTING | WRITE_THROUGH; both paths are on the same volume.
        if not move(str(source), str(target), 0x1 | 0x8):
            raise ctypes.WinError(ctypes.get_last_error())
    else:
        os.replace(source, target)


def _destinations(staged, links, root, remove):
    directories = []
    files = []
    for source in staged.rglob("*"):
        relative = source.relative_to(staged)
        if source.is_dir():
            directories.append(relative)
        else:
            files.append(relative)
    files.extend(links)
    for relative in directories:
        target = root / relative
        if target.resolve() != target or (target.exists() and not target.is_dir()):
            raise ValueError("Expected an ordinary destination directory")
    for relative in (*files, *remove):
        target = root / relative
        if target.parent.resolve() != target.parent or target.is_relative_to(staged):
            raise ValueError("Invalid destination parent directory")
        if not target.is_symlink() and (
            target.resolve() != target or (target.exists() and not target.is_file())
        ):
            raise ValueError("Expected an ordinary destination file or symbolic link")
    return directories, files


def _install(staged, links, root, *, remove=(), transaction=None, after_install=None):
    directories, files = _destinations(staged, links, root, remove)
    # Reserve deterministic siblings only for a journaled restore. On replay,
    # discard exactly the scratch files this transaction could have left behind.
    reserved = {}
    if transaction:
        for index, relative in enumerate(sorted([*files, *remove])):
            base = root / relative.parent / f".pagermaid-restore-{transaction}-{index}"
            for role in ("new", "old"):
                path = base.with_suffix("." + role)
                if (
                    path.relative_to(root) in links
                    or (staged / path.relative_to(root)).exists()
                ):
                    raise ValueError("Archive member collides with transaction scratch")
                _discard(path)
                reserved[relative, role] = path

    created = []
    scratch = set()
    installed = []
    complete = False
    try:
        for relative in sorted(directories, key=lambda path: len(path.parts)):
            directory = root / relative
            if not directory.exists():
                directory.mkdir()
                created.append(directory)
                if transaction:
                    _sync_directory(directory.parent)

        # Journal/WAL files belong to the old database image. Include their
        # removal in the same rollback as the replacement main database.
        for relative in remove:
            target = root / relative
            if target.exists() or target.is_symlink():
                previous = _temporary_sibling(
                    target, scratch, reserved.get((relative, "old"))
                )
                _durable_replace(target, previous)
                installed.append((target, previous))
                _sync_directory(target.parent)

        for relative in files:
            target = root / relative
            pending = _temporary_sibling(
                target, scratch, reserved.get((relative, "new"))
            )
            if relative in links:
                referent = links[relative]
                pending.unlink()
                os.symlink(
                    os.path.relpath(root / referent, target.parent),
                    pending,
                    target_is_directory=(staged / referent).is_dir(),
                )
            else:
                # Flush through the writable descriptor before copying any
                # read-only permission bits (FlushFileBuffers needs write access).
                with (
                    (staged / relative).open("rb") as source,
                    pending.open("wb") as dest,
                ):
                    shutil.copyfileobj(source, dest)
                    if transaction:
                        dest.flush()
                        os.fsync(dest.fileno())
                shutil.copystat(staged / relative, pending)
            previous = _save_original(target, scratch, reserved.get((relative, "old")))
            # The staged archive, data and plugins can reside on three mounts.
            if transaction:
                _durable_replace(pending, target)
            else:
                os.replace(pending, target)
            installed.append((target, previous))
            if transaction:
                _sync_directory(target.parent)
        if after_install:
            after_install()
        complete = True
    except BaseException as error:
        failures = []
        for target, previous in reversed(installed):
            try:
                if previous is None:
                    _discard(target)
                else:
                    if os.name == "nt" and target.exists() and not target.is_symlink():
                        target.chmod(stat.S_IWRITE)
                    os.replace(previous, target)
            except OSError as rollback_error:
                if previous is not None:
                    scratch.discard(previous)
                failures.append(
                    f"{target}: {rollback_error} (saved original: {previous})"
                )
        if failures:
            raise OSError(
                "Restore rollback incomplete: " + ", ".join(failures)
            ) from error
        raise
    finally:
        for path in scratch:
            _discard(path)
        if not complete:
            for directory in reversed(created):
                with suppress(OSError):
                    directory.rmdir()


def restore_archive(filename, dirs, *, allowed_roots=None):
    """Overlay files and directories from a gzip tar archive.

    Hard links restore the contents of an archived regular file. Relative symbolic
    links can target files or directories present in the archive and require host
    symlink support. Dangling links, link chains and special files are rejected.
    """
    root = Path(dirs).resolve()
    root.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory() as workspace:
        staged = Path(workspace).resolve()
        with tarfile.open(filename, "r:gz") as archive:
            links = _unpack(archive, staged, allowed_roots)
        _install(staged, links, root)
