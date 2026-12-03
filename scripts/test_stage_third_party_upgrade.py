#!/usr/bin/env python3
"""Focused TP.7 upgrade staging tests, with no network or Rust build."""

import hashlib
import importlib.util
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location("third_party_upgrade", Path(__file__).with_name("stage-third-party-upgrade.py"))
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)
RECON = MODULE.RECON


class UpgradeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.patch_root = self.root / "third_party" / "patches"
        (self.patch_root / "sample").mkdir(parents=True)
        self.live = self.root / "third_party" / "sample"
        self.live.mkdir()
        self.old_cargo = b'[package]\nname = "sample"\nversion = "1.0.0"\n'
        self.new_cargo = b'[package]\nname = "sample"\nversion = "2.0.0"\n'
        (self.live / "Cargo.toml").write_bytes(self.old_cargo)
        (self.live / "source.txt").write_bytes(b"patched\n")
        self.patch = self.patch_root / "sample" / "0001-change.patch"
        self.patch.write_bytes(b"diff --git a/source.txt b/source.txt\n--- a/source.txt\n+++ b/source.txt\n@@ -1 +1 @@\n-upstream\n+patched\n")
        (self.patch_root / "sample" / "series").write_text(self.patch.name + "\n")
        self.archive = self.root / "sample-2.0.0.crate"
        self.make_archive(b"upstream\n")
        self.entry = {
            "name": "sample", "version": "1.0.0", "archive": "sample-1.0.0.crate",
            "sha256": "0" * 64, "upstream_vcs": {"git": {"sha1": "old"}},
            "patches": [self.patch.name],
            "patches_sha256": {self.patch.name: RECON.sha256(self.patch)},
            "remove": [".cargo_vcs_info.json"],
            "files_sha256": {
                "Cargo.toml": hashlib.sha256(self.old_cargo).hexdigest(),
                "source.txt": hashlib.sha256(b"patched\n").hexdigest(),
            },
            "file_modes": {"Cargo.toml": "0644", "source.txt": "0644"},
            "executable_files": [],
        }
        (self.patch_root / "manifest.json").write_text(json.dumps({"schema_version": 1, "libraries": [self.entry]}))
        self.previous_root, self.previous_patches = RECON.ROOT, RECON.PATCH_ROOT
        RECON.ROOT, RECON.PATCH_ROOT = self.root, self.patch_root
        self.addCleanup(self.restore_globals)

    def restore_globals(self):
        RECON.ROOT, RECON.PATCH_ROOT = self.previous_root, self.previous_patches

    def make_archive(self, source):
        files = {
            "Cargo.toml": self.new_cargo,
            "source.txt": source,
            ".cargo_vcs_info.json": b'{"git":{"sha1":"new"}}',
        }
        with tarfile.open(self.archive, "w:gz") as tar:
            for name, data in files.items():
                info = tarfile.TarInfo("sample-2.0.0/" + name)
                info.size = len(data)
                info.mode = 0o644
                tar.addfile(info, io.BytesIO(data))

    def test_new_version_is_staged_with_report_and_live_tree_untouched(self):
        stage = self.root / "stage"
        report = MODULE.stage_upgrade(self.entry, self.archive, RECON.sha256(self.archive), stage)
        self.assertEqual((stage / "sample" / "source.txt").read_bytes(), b"patched\n")
        self.assertEqual((stage / "sample" / "Cargo.toml").read_bytes(), self.new_cargo)
        self.assertEqual(report["patches_applied_in_order"], [self.patch.name])
        self.assertEqual(report["difference_from_current"]["changed"], ["Cargo.toml"])
        self.assertEqual(json.loads((stage / "upgrade-report.json").read_text())["archive_sha256"], RECON.sha256(self.archive))
        self.assertEqual((self.live / "Cargo.toml").read_bytes(), self.old_cargo)
        self.assertFalse((stage / "sample" / ".git").exists())
        self.assertFalse((stage / "sample" / ".cargo_vcs_info.json").exists())
        with self.assertRaises(RECON.ReconstructionError):
            MODULE.stage_upgrade(self.entry, self.archive, RECON.sha256(self.archive), stage)

    def test_conflict_stops_without_stage(self):
        self.make_archive(b"already fixed\n")
        stage = self.root / "stage"
        with self.assertRaisesRegex(RECON.ReconstructionError, "stopped at 0001-change.patch"):
            MODULE.stage_upgrade(self.entry, self.archive, RECON.sha256(self.archive), stage)
        self.assertFalse(stage.exists())
        self.assertEqual((self.live / "source.txt").read_bytes(), b"patched\n")

    def test_wrong_hash_and_dirty_live_tree_stop(self):
        stage = self.root / "stage"
        with self.assertRaises(RECON.ReconstructionError):
            MODULE.stage_upgrade(self.entry, self.archive, "0" * 64, stage)
        self.assertFalse(stage.exists())
        (self.live / "source.txt").write_bytes(b"local edit\n")
        with self.assertRaises(RECON.ReconstructionError):
            MODULE.stage_upgrade(self.entry, self.archive, RECON.sha256(self.archive), stage)
        self.assertFalse(stage.exists())
        self.assertEqual((self.live / "source.txt").read_bytes(), b"local edit\n")

    def test_interrupted_upgrade_cleans_stage_and_preserves_checkout(self):
        lockfile = self.root / "Cargo.lock"
        lockfile.write_bytes(b"locked version 1\n")
        original = RECON.git

        def interrupted(cwd, *args):
            if args[0] == "init":
                original(cwd, *args)
            else:
                raise KeyboardInterrupt()

        RECON.git = interrupted
        self.addCleanup(setattr, RECON, "git", original)
        stage = self.root / "stage"
        with self.assertRaises(KeyboardInterrupt):
            MODULE.stage_upgrade(self.entry, self.archive, RECON.sha256(self.archive), stage)
        self.assertFalse(stage.exists())
        self.assertEqual(list(self.root.glob(".sample-upgrade-*")), [])
        self.assertEqual((self.live / "source.txt").read_bytes(), b"patched\n")
        self.assertEqual(lockfile.read_bytes(), b"locked version 1\n")


if __name__ == "__main__":
    unittest.main()
