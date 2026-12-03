#!/usr/bin/env python3
"""Stage a reviewed third-party crate upgrade without changing the checkout."""

import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile

SCRIPT = Path(__file__).with_name("reconstruct-third-party.py")
SPEC = importlib.util.spec_from_file_location("third_party_reconstruction", SCRIPT)
RECON = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(RECON)


def candidate_version(name, archive):
    filename = archive.name
    prefix = f"{name}-"
    if not filename.startswith(prefix) or not filename.endswith(".crate"):
        raise RECON.ReconstructionError(f"archive must be named {name}-VERSION.crate")
    version = filename[len(prefix):-6]
    if not RECON.IDENT.fullmatch(version):
        raise RECON.ReconstructionError(f"invalid candidate version: {version}")
    return version


def inventory(directory):
    if directory.is_symlink() or not directory.is_dir():
        raise RECON.ReconstructionError(f"missing or unsafe crate directory: {directory}")
    paths = []
    files = {}
    modes = {}
    for path in directory.rglob("*"):
        relative = path.relative_to(directory).as_posix()
        RECON.safe_path(relative)
        if path.is_symlink():
            raise RECON.ReconstructionError(f"unexpected symlink: {relative}")
        if path.is_file():
            paths.append(relative)
            files[relative] = RECON.sha256(path)
            modes[relative] = format(path.stat().st_mode & 0o777, "04o")
        elif not path.is_dir():
            raise RECON.ReconstructionError(f"unsupported file: {relative}")
    RECON.unique_paths(paths, "candidate file")
    return files, modes


def stage_upgrade(entry, archive, expected_sha, output):
    name = entry["name"]
    version = candidate_version(name, archive)
    if not RECON.SHA256.fullmatch(expected_sha):
        raise RECON.ReconstructionError("candidate SHA-256 must be 64 lowercase hex characters")
    if output.exists() or output.is_symlink():
        raise RECON.ReconstructionError(f"stage destination already exists: {output}")
    if not output.parent.is_dir():
        raise RECON.ReconstructionError(f"stage parent does not exist: {output.parent}")

    # A dirty vendored tree needs manual reconciliation before its upgrade can
    # be reviewed against the pinned baseline. Nothing in that tree is changed.
    RECON.verify_tree(RECON.ROOT / "third_party" / name, entry)

    with tempfile.TemporaryDirectory(prefix=f".{name}-upgrade-", dir=output.parent) as temp_name:
        temp = Path(temp_name)
        candidate = temp / name
        vcs_info = RECON.extract_archive(archive, candidate, {
            "name": name, "version": version, "sha256": expected_sha,
        })
        RECON.git(candidate, "init", "-q")
        RECON.git(candidate, "add", "-A")
        applied = []
        for patch_name in entry["patches"]:
            patch = RECON.PATCH_ROOT / name / patch_name
            try:
                RECON.git(candidate, "apply", "--check", "--index", str(patch))
                RECON.git(candidate, "apply", "--index", str(patch))
            except RECON.ReconstructionError as exc:
                raise RECON.ReconstructionError(f"{name}: stopped at {patch_name}: {exc}") from exc
            applied.append(patch_name)
        for relative in entry["remove"]:
            target = candidate.joinpath(*RECON.PurePosixPath(relative).parts)
            if not target.is_file() or target.is_symlink():
                raise RECON.ReconstructionError(f"{name}: listed removal is absent or not a file: {relative}")
            target.unlink()
        shutil.rmtree(candidate / ".git")
        hashes, modes = inventory(candidate)
        prior = entry["files_sha256"]
        prior_modes = entry["file_modes"]
        added = sorted(set(hashes) - set(prior))
        removed = sorted(set(prior) - set(hashes))
        changed = sorted(path for path in set(hashes) & set(prior) if hashes[path] != prior[path])
        mode_changed = (sorted(path for path in set(modes) & set(prior_modes) if modes[path] != prior_modes[path])
                        if os.name != "nt" else [])
        report = {
            "status": "requires_manual_review",
            "library": name,
            "from_version": entry["version"],
            "to_version": version,
            "archive": archive.name,
            "archive_sha256": expected_sha,
            "upstream_vcs": vcs_info,
            "patches_applied_in_order": applied,
            "explicit_removals": entry["remove"],
            "difference_from_current": {
                "added": added, "removed": removed, "changed": changed,
                "mode_changed": mode_changed,
            },
            "mode_analysis": "available" if os.name != "nt" else "unavailable_on_windows",
            "candidate_files_sha256": hashes,
            "candidate_file_modes": modes if os.name != "nt" else None,
            "review": [
                "Inspect upstream changes and confirm each local patch is still needed.",
                "Review licenses and platform behavior on Windows, Linux and macOS.",
                "Update the manifest, Cargo.toml and Cargo.lock only after review and tests.",
                "Keep the previous vendored source and Git commit available for rollback.",
            ],
        }
        (temp / "upgrade-report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if output.exists() or output.is_symlink():
            raise RECON.ReconstructionError(f"stage destination already exists: {output}")
        temp.rename(output)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--library", required=True, help="pinned library name")
    parser.add_argument("--archive", required=True, type=Path, help="new published .crate archive")
    parser.add_argument("--sha256", required=True, help="expected SHA-256 obtained independently")
    parser.add_argument("--stage", required=True, type=Path, help="new directory for candidate and report")
    args = parser.parse_args()
    try:
        entries = {entry["name"]: entry for entry in RECON.manifest_entries(RECON.PATCH_ROOT / "manifest.json")}
        if args.library not in entries:
            raise RECON.ReconstructionError(f"unknown library: {args.library}")
        report = stage_upgrade(entries[args.library], args.archive, args.sha256, args.stage)
    except (RECON.ReconstructionError, OSError) as exc:
        print(f"third-party upgrade staging failed: {exc}", file=sys.stderr)
        return 1
    diff = report["difference_from_current"]
    print(f"Staged {args.library} {report['from_version']} -> {report['to_version']} at {args.stage}")
    mode_summary = str(len(diff["mode_changed"])) if report["mode_analysis"] == "available" else "unavailable on Windows"
    print(f"Applied {len(report['patches_applied_in_order'])} patches; added={len(diff['added'])}, removed={len(diff['removed'])}, changed={len(diff['changed'])}, mode-changed={mode_summary}")
    print(f"Review {args.stage / 'upgrade-report.json'} before changing the repository")
    return 0


if __name__ == "__main__":
    sys.exit(main())
