#!/usr/bin/env python3
"""Focused safety tests for reconstruct-third-party.py (Python stdlib only)."""

import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location("third_party_reconstruction", Path(__file__).with_name("reconstruct-third-party.py"))
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class ReconstructionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.patch_root = self.root / "patches"
        (self.patch_root / "sample").mkdir(parents=True)
        (self.patch_root / "sample" / "series").write_text("")
        self.archive_dir = self.root / "archives"
        self.archive_dir.mkdir()
        self.archive = self.archive_dir / "sample-1.0.0.crate"
        self.files = {
            "Cargo.toml": b'[package]\nname = "sample"\nversion = "1.0.0"\n',
            ".cargo_vcs_info.json": b'{"git":{"sha1":"abc","dirty":false}}',
            "source.txt": b"upstream\n",
        }
        self.make_archive()
        self.entry = {
            "name": "sample", "version": "1.0.0", "archive": self.archive.name,
            "sha256": MODULE.sha256(self.archive),
            "upstream_vcs": json.loads(self.files[".cargo_vcs_info.json"]),
            "patches": [], "remove": [".cargo_vcs_info.json"],
            "patches_sha256": {},
            "files_sha256": {name: hashlib.sha256(data).hexdigest() for name, data in self.files.items() if name != ".cargo_vcs_info.json"},
            "file_modes": {name: "0644" for name in self.files if name != ".cargo_vcs_info.json"},
            "executable_files": [],
        }
        self.old_root, self.old_patch_root = MODULE.ROOT, MODULE.PATCH_ROOT
        MODULE.ROOT, MODULE.PATCH_ROOT = self.root, self.patch_root
        self.addCleanup(self.restore_globals)

    def restore_globals(self):
        MODULE.ROOT, MODULE.PATCH_ROOT = self.old_root, self.old_patch_root

    def make_archive(self, extra=None):
        with tarfile.open(self.archive, "w:gz") as tar:
            for name, data in {**self.files, **(extra or {})}.items():
                info = tarfile.TarInfo("sample-1.0.0/" + name)
                info.size = len(data)
                info.mode = 0o644
                tar.addfile(info, io.BytesIO(data))

    def save_manifest(self):
        (self.patch_root / "manifest.json").write_text(json.dumps({"schema_version": 1, "libraries": [self.entry]}))

    def run_cli(self, *args, with_archives=True):
        self.save_manifest()
        previous = sys.argv
        sys.argv = ["reconstruct-third-party.py"]
        if with_archives:
            sys.argv.extend(["--archives", str(self.archive_dir)])
        sys.argv.extend(map(str, args))
        try:
            stdout, stderr = io.StringIO(), io.StringIO()
            with contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(stdout):
                result = MODULE.main()
            self.last_stdout, self.last_stderr = stdout.getvalue(), stderr.getvalue()
            return result
        finally:
            sys.argv = previous

    def test_offline_stage_and_exact_files(self):
        stage = self.root / "stage"
        original = MODULE.urlopen
        MODULE.urlopen = lambda *args, **kwargs: self.fail("offline mode attempted a download")
        try:
            self.assertEqual(self.run_cli("--stage", stage), 0, self.last_stderr)
        finally:
            MODULE.urlopen = original
        self.assertEqual((stage / "sample" / "source.txt").read_bytes(), b"upstream\n")
        self.assertFalse((stage / "sample" / ".git").exists())
        self.assertFalse((stage / "sample" / ".cargo_vcs_info.json").exists())
        self.assertEqual(self.run_cli("--stage", stage), 1)

    def test_missing_and_corrupt_archive_never_publish_stage(self):
        stage = self.root / "stage"
        self.archive.unlink()
        self.assertEqual(self.run_cli("--stage", stage), 1)
        self.assertFalse(stage.exists())
        self.make_archive()
        self.archive.write_bytes(self.archive.read_bytes() + b"corrupt")
        self.assertEqual(self.run_cli("--stage", stage), 1)
        self.assertFalse(stage.exists())
        self.entry["sha256"] = MODULE.sha256(self.archive)
        self.archive.write_bytes(b"not a gzip archive")
        self.entry["sha256"] = MODULE.sha256(self.archive)
        self.assertEqual(self.run_cli("--stage", stage), 1)
        self.assertFalse(stage.exists())

    def test_unsafe_archive_members(self):
        for extra in ({"../escape": b"bad"}, {".git/config": b"bad"}):
            with self.subTest(extra=extra):
                self.make_archive(extra)
                self.entry["sha256"] = MODULE.sha256(self.archive)
                stage = self.root / "stage"
                self.assertEqual(self.run_cli("--stage", stage), 1)
                self.assertFalse(stage.exists())

    def test_archive_link_is_rejected(self):
        with tarfile.open(self.archive, "w:gz") as tar:
            for name, data in self.files.items():
                info = tarfile.TarInfo("sample-1.0.0/" + name)
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
            link = tarfile.TarInfo("sample-1.0.0/link")
            link.type = tarfile.SYMTYPE
            link.linkname = "../../outside"
            tar.addfile(link)
        self.entry["sha256"] = MODULE.sha256(self.archive)
        stage = self.root / "stage"
        self.assertEqual(self.run_cli("--stage", stage), 1)
        self.assertFalse(stage.exists())

    def test_failed_patch_and_hash_mismatch(self):
        patch = self.patch_root / "sample" / "0001-bad.patch"
        patch.write_bytes(b"diff --git a/source.txt b/source.txt\n--- a/source.txt\n+++ b/source.txt\n@@ -1 +1 @@\n-absent\n+changed\n")
        (self.patch_root / "sample" / "series").write_text("0001-bad.patch\n")
        self.entry["patches"] = [patch.name]
        self.entry["patches_sha256"] = {patch.name: MODULE.sha256(patch)}
        stage = self.root / "stage"
        self.assertEqual(self.run_cli("--stage", stage), 1)
        self.assertFalse(stage.exists())
        patch.unlink()
        (self.patch_root / "sample" / "series").write_text("")
        self.entry["patches"] = []
        self.entry["patches_sha256"] = {}
        self.entry["files_sha256"]["source.txt"] = "0" * 64
        self.assertEqual(self.run_cli("--stage", stage), 1)
        self.assertFalse(stage.exists())

    def test_manifest_and_tree_reject_extra_missing_changed(self):
        self.save_manifest()
        entry = list(MODULE.manifest_entries(self.patch_root / "manifest.json"))[0]
        tree = self.root / "tree"
        tree.mkdir()
        (tree / "Cargo.toml").write_bytes(self.files["Cargo.toml"])
        with self.assertRaises(MODULE.ReconstructionError):
            MODULE.verify_tree(tree, entry)
        (tree / "source.txt").write_bytes(b"changed")
        with self.assertRaises(MODULE.ReconstructionError):
            MODULE.verify_tree(tree, entry)
        (tree / "source.txt").write_bytes(b"upstream\n")
        (tree / "extra.txt").write_text("extra")
        with self.assertRaises(MODULE.ReconstructionError):
            MODULE.verify_tree(tree, entry)
        self.entry["remove"].append("../escape")
        self.save_manifest()
        with self.assertRaises(MODULE.ReconstructionError):
            list(MODULE.manifest_entries(self.patch_root / "manifest.json"))
        self.entry["remove"] = [".cargo_vcs_info.json"]
        self.entry["file_modes"]["source.txt"] = "0755"
        self.save_manifest()
        with self.assertRaises(MODULE.ReconstructionError):
            list(MODULE.manifest_entries(self.patch_root / "manifest.json"))

    def test_verify_vendored_only_and_mode(self):
        vendor = self.root / "third_party" / "sample"
        vendor.mkdir(parents=True)
        for name, data in self.files.items():
            if name != ".cargo_vcs_info.json":
                (vendor / name).write_bytes(data)
        self.archive.unlink()
        self.assertEqual(self.run_cli("--verify-vendored-only", with_archives=False), 0)
        if os.name != "nt":
            (vendor / "source.txt").chmod(0o600)
            self.assertEqual(self.run_cli("--verify-vendored-only", with_archives=False), 1)
            (vendor / "source.txt").chmod(0o644)
        (vendor / "source.txt").write_bytes(b"upstream\r\n")
        self.assertEqual(self.run_cli("--verify-vendored-only", with_archives=False), 1)
        (vendor / "source.txt").write_bytes(b"upstream\n")
        (vendor / "extra.txt").write_text("extra")
        self.assertEqual(self.run_cli("--verify-vendored-only", with_archives=False), 1)

    def test_patch_hash_and_series_mismatch(self):
        patch = self.patch_root / "sample" / "0001-change.patch"
        patch.write_bytes(b"diff --git a/source.txt b/source.txt\n--- a/source.txt\n+++ b/source.txt\n@@ -1 +1 @@\n-upstream\n+changed\n")
        self.entry["patches"] = [patch.name]
        self.entry["patches_sha256"] = {patch.name: MODULE.sha256(patch)}
        (self.patch_root / "sample" / "series").write_text(patch.name + "\n")
        self.save_manifest()
        list(MODULE.manifest_entries(self.patch_root / "manifest.json"))
        patch.write_text(patch.read_text() + "# tampered\n")
        with self.assertRaises(MODULE.ReconstructionError):
            list(MODULE.manifest_entries(self.patch_root / "manifest.json"))
        self.entry["patches_sha256"][patch.name] = MODULE.sha256(patch)
        (self.patch_root / "sample" / "series").write_text("")
        self.save_manifest()
        with self.assertRaises(MODULE.ReconstructionError):
            list(MODULE.manifest_entries(self.patch_root / "manifest.json"))

    def test_download_only_missing_archive_and_verify_cache(self):
        data = self.archive.read_bytes()
        self.archive.unlink()
        original = MODULE.urlopen
        calls = []

        def fake_open(request, timeout):
            calls.append(request.full_url)
            return io.BytesIO(data)

        MODULE.urlopen = fake_open
        self.addCleanup(setattr, MODULE, "urlopen", original)
        MODULE.download_missing_archives([self.entry], self.archive_dir)
        self.assertEqual(self.archive.read_bytes(), data)
        self.assertEqual(len(calls), 1)
        MODULE.download_missing_archives([self.entry], self.archive_dir)
        self.assertEqual(len(calls), 1)
        self.archive.write_bytes(b"corrupt cache")
        with self.assertRaises(MODULE.ReconstructionError):
            MODULE.download_missing_archives([self.entry], self.archive_dir)
        self.assertEqual(len(calls), 1)

    def test_removed_patch_is_rejected_without_writing_stage(self):
        patch = self.patch_root / "sample" / "0001-change.patch"
        patch.write_bytes(b"diff --git a/source.txt b/source.txt\n--- a/source.txt\n+++ b/source.txt\n@@ -1 +1 @@\n-upstream\n+changed\n")
        (self.patch_root / "sample" / "series").write_text(patch.name + "\n")
        self.entry["patches"] = [patch.name]
        self.entry["patches_sha256"] = {patch.name: MODULE.sha256(patch)}
        patch.unlink()
        stage = self.root / "stage"
        self.assertEqual(self.run_cli("--stage", stage), 1)
        self.assertFalse(stage.exists())

    def test_patch_dropped_from_manifest_cannot_pass_expected_hash(self):
        patch = self.patch_root / "sample" / "0001-change.patch"
        patch.write_bytes(b"diff --git a/source.txt b/source.txt\n--- a/source.txt\n+++ b/source.txt\n@@ -1 +1 @@\n-upstream\n+patched\n")
        (self.patch_root / "sample" / "series").write_text(patch.name + "\n")
        self.entry["patches"] = [patch.name]
        self.entry["patches_sha256"] = {patch.name: MODULE.sha256(patch)}
        self.entry["files_sha256"]["source.txt"] = hashlib.sha256(b"patched\n").hexdigest()
        self.assertEqual(self.run_cli("--stage", self.root / "stage-ok"), 0, self.last_stderr)
        patch.unlink()
        (self.patch_root / "sample" / "series").write_text("")
        self.entry["patches"] = []
        self.entry["patches_sha256"] = {}
        stage = self.root / "stage"
        # Simulate removing the patch from both series and manifest while
        # retaining the pinned result fingerprint.
        self.assertEqual(self.run_cli("--stage", stage), 1)
        self.assertFalse(stage.exists())

    def test_interrupted_reconstruction_cleans_stage_and_preserves_live_tree(self):
        live = self.root / "third_party" / "sample"
        live.mkdir(parents=True)
        sentinel = live / "local-edit.txt"
        sentinel.write_bytes(b"keep my work\n")
        original = MODULE.git

        def interrupted(cwd, *args):
            if args[0] == "init":
                original(cwd, *args)
            else:
                raise KeyboardInterrupt()

        MODULE.git = interrupted
        self.addCleanup(setattr, MODULE, "git", original)
        stage = self.root / "stage"
        with self.assertRaises(KeyboardInterrupt):
            self.run_cli("--stage", stage)
        self.assertFalse(stage.exists())
        self.assertEqual(list(self.root.glob("mavplayer-third-party-*")), [])
        self.assertEqual(sentinel.read_bytes(), b"keep my work\n")

    def test_interrupted_download_removes_partial_file(self):
        self.archive.unlink()
        original = MODULE.urlopen

        class InterruptedResponse:
            def __init__(self):
                self.reads = 0

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

            def read(self, size):
                self.reads += 1
                if self.reads == 1:
                    return b"partial archive"
                raise KeyboardInterrupt()

        MODULE.urlopen = lambda *args, **kwargs: InterruptedResponse()
        self.addCleanup(setattr, MODULE, "urlopen", original)
        with self.assertRaises(KeyboardInterrupt):
            MODULE.download_missing_archives([self.entry], self.archive_dir)
        self.assertFalse(self.archive.exists())
        self.assertEqual(list(self.archive_dir.glob(".crate-download-*")), [])


if __name__ == "__main__":
    unittest.main()
