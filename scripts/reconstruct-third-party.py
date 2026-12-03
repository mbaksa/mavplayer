#!/usr/bin/env python3
"""Reconstruct pinned third-party crates from verified archives and ordered patches."""

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]
PATCH_ROOT = ROOT / "third_party" / "patches"
MAX_MEMBER_SIZE = 64 * 1024 * 1024
MAX_ARCHIVE_BYTES = 512 * 1024 * 1024
SHA256 = re.compile(r"[0-9a-f]{64}\Z")
FILE_MODE = re.compile(r"0[0-7]{3}\Z")
IDENT = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]*\Z")
CARGO_NAME = re.compile(rb'(?m)^name\s*=\s*"([^"]+)"\s*$')
CARGO_VERSION = re.compile(rb'(?m)^version\s*=\s*"([^"]+)"\s*$')
WINDOWS_RESERVED = {"CON", "PRN", "AUX", "NUL", *(f"COM{i}" for i in range(1, 10)), *(f"LPT{i}" for i in range(1, 10))}


class ReconstructionError(Exception):
    pass


def safe_path(value, *, single=False):
    if not isinstance(value, str) or not value or "\\" in value or "\0" in value:
        raise ReconstructionError(f"unsafe path: {value!r}")
    path = PurePosixPath(value)
    if path.is_absolute() or value != path.as_posix() or any(part in ("", ".", "..") for part in value.split("/")):
        raise ReconstructionError(f"unsafe path: {value!r}")
    if single and len(path.parts) != 1:
        raise ReconstructionError(f"expected one path component: {value!r}")
    for part in path.parts:
        if part.casefold() == ".git":
            raise ReconstructionError(f"reserved Git path: {value!r}")
        if (part.endswith((" ", ".")) or any(char in part for char in ':<>"|?*')
                or part.split(".")[0].upper() in WINDOWS_RESERVED):
            raise ReconstructionError(f"non-portable path: {value!r}")
    return path


def unique_paths(paths, label):
    seen = set()
    folded = set()
    for value in paths:
        safe_path(value)
        if value in seen or value.casefold() in folded:
            raise ReconstructionError(f"duplicate or case-colliding {label}: {value}")
        seen.add(value)
        folded.add(value.casefold())


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def download_missing_archives(entries, archive_dir):
    archive_dir.mkdir(parents=True, exist_ok=True)
    for entry in entries:
        target = archive_dir / entry["archive"]
        if target.exists() or target.is_symlink():
            if not target.is_file() or sha256(target) != entry["sha256"]:
                raise ReconstructionError(f"cached archive SHA-256 mismatch: {target}")
            print(f"{entry['name']}: verified cached archive")
            continue
        url = f"https://crates.io/api/v1/crates/{entry['name']}/{entry['version']}/download"
        temporary = None
        try:
            with tempfile.NamedTemporaryFile(prefix=".crate-download-", dir=archive_dir, delete=False) as output:
                temporary = Path(output.name)
                request = Request(url, headers={"User-Agent": "MavPlayer third-party integrity check"})
                with urlopen(request, timeout=30) as response:
                    total = 0
                    while chunk := response.read(1024 * 1024):
                        total += len(chunk)
                        if total > MAX_ARCHIVE_BYTES:
                            raise ReconstructionError(f"download exceeds size limit: {entry['archive']}")
                        output.write(chunk)
            if sha256(temporary) != entry["sha256"]:
                raise ReconstructionError(f"downloaded archive SHA-256 mismatch: {entry['archive']}")
            if target.exists() or target.is_symlink():
                raise ReconstructionError(f"archive destination appeared during download: {target}")
            temporary.rename(target)
            print(f"{entry['name']}: downloaded and verified archive")
        except OSError as exc:
            raise ReconstructionError(f"archive download failed for {entry['name']}: {exc}") from exc
        finally:
            if temporary is not None:
                temporary.unlink(missing_ok=True)


def manifest_entries(path):
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise ReconstructionError(f"cannot read manifest: {exc}") from exc
    if not isinstance(data, dict) or data.get("schema_version") != 1 or not isinstance(data.get("libraries"), list):
        raise ReconstructionError("unsupported manifest schema")
    names = set()
    archives = set()
    for entry in data["libraries"]:
        if not isinstance(entry, dict):
            raise ReconstructionError("library entry must be an object")
        name, version, archive = (entry.get(key) for key in ("name", "version", "archive"))
        if not isinstance(name, str) or not IDENT.fullmatch(name) or not isinstance(version, str) or not IDENT.fullmatch(version):
            raise ReconstructionError("invalid crate name or version")
        safe_path(archive, single=True)
        if archive != f"{name}-{version}.crate" or name in names or archive in archives:
            raise ReconstructionError(f"inconsistent crate identity: {name}")
        names.add(name)
        archives.add(archive)
        if not isinstance(entry.get("sha256"), str) or not SHA256.fullmatch(entry["sha256"]):
            raise ReconstructionError(f"invalid archive hash: {name}")
        patches, remove, expected = (entry.get(key) for key in ("patches", "remove", "files_sha256"))
        patch_hashes, file_modes = (entry.get(key) for key in ("patches_sha256", "file_modes"))
        executable = entry.get("executable_files", [])
        if (not isinstance(patches, list) or not isinstance(remove, list) or not isinstance(expected, dict)
                or not isinstance(patch_hashes, dict) or not isinstance(file_modes, dict)
                or not isinstance(executable, list) or not isinstance(entry.get("upstream_vcs"), dict)):
            raise ReconstructionError(f"invalid manifest fields: {name}")
        unique_paths(patches, "patch")
        unique_paths(remove, "removal")
        unique_paths(expected, "expected file")
        unique_paths([*remove, *expected], "result")
        unique_paths(executable, "executable file")
        if any(len(PurePosixPath(p).parts) != 1 or not p.endswith(".patch") for p in patches):
            raise ReconstructionError(f"invalid patch filename: {name}")
        if (set(patch_hashes) != set(patches) or set(file_modes) != set(expected)
                or not set(executable) <= set(expected)):
            raise ReconstructionError(f"conflicting path lists: {name}")
        for filename, digest in patch_hashes.items():
            if not isinstance(digest, str) or not SHA256.fullmatch(digest):
                raise ReconstructionError(f"invalid patch hash: {name}/{filename}")
        for relative, digest in expected.items():
            if not isinstance(digest, str) or not SHA256.fullmatch(digest):
                raise ReconstructionError(f"invalid expected hash: {name}/{relative}")
            mode = file_modes[relative]
            if not isinstance(mode, str) or not FILE_MODE.fullmatch(mode):
                raise ReconstructionError(f"invalid file mode: {name}/{relative}")
        if {path for path, mode in file_modes.items() if int(mode, 8) & 0o111} != set(executable):
            raise ReconstructionError(f"executable file list/modes mismatch: {name}")
        series = PATCH_ROOT / name / "series"
        try:
            lines = series.read_text(encoding="utf-8").splitlines()
        except OSError as exc:
            raise ReconstructionError(f"missing series for {name}: {exc}") from exc
        if lines != patches:
            raise ReconstructionError(f"manifest/series mismatch for {name}")
        actual_patches = {p.name for p in (PATCH_ROOT / name).glob("*.patch")}
        if actual_patches != set(patches):
            raise ReconstructionError(f"patch files/series mismatch for {name}")
        for patch in patches:
            path = PATCH_ROOT / name / patch
            if sha256(path) != patch_hashes[patch]:
                raise ReconstructionError(f"patch SHA-256 mismatch: {name}/{patch}")
            validate_patch(path)
        yield entry


def validate_patch(path):
    try:
        contents = path.read_bytes()
    except OSError as exc:
        raise ReconstructionError(f"cannot read {path}: {exc}") from exc
    if b"\r" in contents:
        raise ReconstructionError(f"patch contains CR byte: {path}")
    for line in contents.splitlines():
        if line.startswith(b"diff --git "):
            try:
                left, right = line.decode("utf-8").removeprefix("diff --git ").split(" ")
            except (UnicodeDecodeError, ValueError) as exc:
                raise ReconstructionError(f"malformed diff header: {path}") from exc
            if not left.startswith("a/") or not right.startswith("b/") or left[2:] != right[2:]:
                raise ReconstructionError(f"unsafe diff header: {path}")
            safe_path(left[2:])
    if b"diff --git " not in contents:
        raise ReconstructionError(f"empty patch: {path}")


def extract_archive(archive, destination, entry):
    if not archive.is_file():
        raise ReconstructionError(f"archive missing: {archive}")
    if archive.stat().st_size > MAX_ARCHIVE_BYTES or sha256(archive) != entry["sha256"]:
        raise ReconstructionError(f"archive SHA-256 mismatch: {archive}")
    root = f'{entry["name"]}-{entry["version"]}'
    seen = set()
    folded = set()
    total_size = 0
    try:
        with tarfile.open(archive, "r:gz") as source:
            for member in source:
                path = safe_path(member.name)
                if len(path.parts) < 2 or path.parts[0] != root:
                    raise ReconstructionError(f"unexpected archive root: {member.name}")
                relative = PurePosixPath(*path.parts[1:]).as_posix()
                if relative in seen or relative.casefold() in folded:
                    raise ReconstructionError(f"duplicate archive member: {member.name}")
                seen.add(relative)
                folded.add(relative.casefold())
                if not member.isfile() or member.size > MAX_MEMBER_SIZE or member.mode & ~0o777:
                    raise ReconstructionError(f"unsupported archive member: {member.name}")
                total_size += member.size
                if total_size > MAX_ARCHIVE_BYTES:
                    raise ReconstructionError(f"archive expands beyond size limit: {archive}")
                target = destination.joinpath(*PurePosixPath(relative).parts)
                target.parent.mkdir(parents=True, exist_ok=True)
                extracted = source.extractfile(member)
                if extracted is None:
                    raise ReconstructionError(f"cannot extract: {member.name}")
                with extracted, target.open("wb") as output:
                    shutil.copyfileobj(extracted, output)
                target.chmod(member.mode & 0o777)
    except (tarfile.TarError, OSError, EOFError) as exc:
        raise ReconstructionError(f"archive extraction failed: {exc}") from exc
    cargo = destination / "Cargo.toml"
    try:
        cargo_bytes = cargo.read_bytes()
    except OSError as exc:
        raise ReconstructionError(f"missing Cargo.toml: {exc}") from exc
    name = CARGO_NAME.search(cargo_bytes)
    version = CARGO_VERSION.search(cargo_bytes)
    if not name or not version or name.group(1).decode() != entry["name"] or version.group(1).decode() != entry["version"]:
        raise ReconstructionError(f"Cargo.toml identity mismatch: {archive}")
    vcs = destination / ".cargo_vcs_info.json"
    try:
        vcs_info = json.loads(vcs.read_text(encoding="utf-8"))
        if "upstream_vcs" in entry and vcs_info != entry["upstream_vcs"]:
            raise ReconstructionError(f"upstream VCS mismatch: {archive}")
    except (OSError, ValueError) as exc:
        raise ReconstructionError(f"invalid upstream VCS metadata: {exc}") from exc
    return vcs_info


def git(cwd, *args):
    result = subprocess.run(["git", "-c", "core.autocrlf=false", "-c", "core.eol=lf",
                             "-c", "core.safecrlf=true", *args], cwd=cwd,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if result.returncode:
        raise ReconstructionError(f"git {' '.join(args)} failed: {result.stderr.strip()}")


def remove_git_metadata(directory):
    def clear_readonly_and_retry(operation, path, error):
        os.chmod(path, stat.S_IREAD | stat.S_IWRITE)
        operation(path)

    shutil.rmtree(directory / ".git", onerror=clear_readonly_and_retry)


def verify_tree(directory, entry):
    if directory.is_symlink() or not directory.is_dir():
        raise ReconstructionError(f"missing or unsafe crate directory: {directory}")
    expected = entry["files_sha256"]
    actual = {}
    for path in directory.rglob("*"):
        if path.is_symlink():
            raise ReconstructionError(f"unexpected symlink: {path}")
        if path.is_file():
            actual[path.relative_to(directory).as_posix()] = path
        elif not path.is_dir():
            raise ReconstructionError(f"unsupported file: {path}")
    missing = sorted(set(expected) - set(actual))
    extra = sorted(set(actual) - set(expected))
    changed = sorted(p for p in set(expected) & set(actual) if sha256(actual[p]) != expected[p])
    if missing or extra or changed:
        raise ReconstructionError(f"file mismatch: missing={missing[:10]}, extra={extra[:10]}, changed={changed[:10]}")
    if os.name != "nt":
        wrong_mode = sorted(p for p, path in actual.items()
                            if format(path.stat().st_mode & 0o777, "04o") != entry["file_modes"][p])
        if wrong_mode:
            raise ReconstructionError(f"file mode mismatch: {wrong_mode[:10]}")


def reconstruct(entry, archive_dir, destination):
    archive = archive_dir / entry["archive"]
    extract_archive(archive, destination, entry)
    git(destination, "init", "-q")
    git(destination, "add", "-A")
    for filename in entry["patches"]:
        patch = PATCH_ROOT / entry["name"] / filename
        git(destination, "apply", "--check", "--index", str(patch))
        git(destination, "apply", "--index", str(patch))
    for relative in entry["remove"]:
        target = destination.joinpath(*PurePosixPath(relative).parts)
        if not target.is_file() or target.is_symlink():
            raise ReconstructionError(f"listed removal is absent or not a file: {relative}")
        target.unlink()
    remove_git_metadata(destination)
    verify_tree(destination, entry)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archives", type=Path, help="directory containing original .crate archives")
    parser.add_argument("--download-missing", action="store_true", help="fetch absent pinned archives from crates.io and verify before use")
    parser.add_argument("--stage", type=Path, help="new output directory for verified reconstructed crates")
    parser.add_argument("--check-vendored", action="store_true", help="compare current third_party crates with pinned file hashes")
    parser.add_argument("--verify-vendored-only", action="store_true", help="check current third_party crates and patch inventory without archives")
    parser.add_argument("--library", action="append", help="reconstruct only the named library (repeatable)")
    args = parser.parse_args()
    try:
        entries = list(manifest_entries(PATCH_ROOT / "manifest.json"))
        if args.verify_vendored_only and (args.archives or args.stage or args.check_vendored or args.download_missing):
            raise ReconstructionError("--verify-vendored-only cannot be combined with archive, stage or check options")
        if not args.verify_vendored_only and not args.archives:
            raise ReconstructionError("--archives is required for reconstruction")
        selected = set(args.library or (entry["name"] for entry in entries))
        if selected - {entry["name"] for entry in entries}:
            raise ReconstructionError(f"unknown libraries: {sorted(selected - {entry['name'] for entry in entries})}")
        entries = [entry for entry in entries if entry["name"] in selected]
        if args.verify_vendored_only:
            for entry in entries:
                name = entry["name"]
                try:
                    verify_tree(ROOT / "third_party" / name, entry)
                except ReconstructionError as exc:
                    raise ReconstructionError(f"{name}: {exc}") from exc
                print(f"{name}: vendored tree verified ({len(entry['files_sha256'])} files)")
            return 0
        if args.stage and (args.stage.exists() or args.stage.is_symlink()):
            raise ReconstructionError(f"stage destination already exists: {args.stage}")
        if args.stage and not args.stage.parent.is_dir():
            raise ReconstructionError(f"stage parent does not exist: {args.stage.parent}")
        if args.download_missing:
            download_missing_archives(entries, args.archives)
        with tempfile.TemporaryDirectory(prefix="mavplayer-third-party-", dir=args.stage.parent if args.stage else None) as temp_name:
            temp = Path(temp_name)
            for entry in entries:
                name = entry["name"]
                try:
                    reconstruct(entry, args.archives, temp / name)
                    if args.check_vendored:
                        verify_tree(ROOT / "third_party" / name, entry)
                except ReconstructionError as exc:
                    raise ReconstructionError(f"{name}: {exc}") from exc
                print(f"{name}: reconstructed and verified ({len(entry['files_sha256'])} files)")
            if args.stage:
                if args.stage.exists() or args.stage.is_symlink():
                    raise ReconstructionError(f"stage destination already exists: {args.stage}")
                temp.rename(args.stage)
                print(f"Verified stage: {args.stage}")
    except (ReconstructionError, OSError) as exc:
        print(f"third-party reconstruction failed: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
