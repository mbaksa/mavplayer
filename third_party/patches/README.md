# Reconstructing patched crates

This inventory pins the published `.crate` archives for six local crates. It was generated from the current vendored source and the original archives on 2026-12-03 because the earlier TP.4 inventory ZIP was unavailable in this checkout. The seven Git patches reproduce the current source byte for byte; the GPUI window move change is the second GPUI patch. `manifest.json` records archive and patch SHA-256, upstream VCS metadata, ordered patches, explicit removals, expected file SHA-256 and POSIX file modes. The original source archives are not committed here.

From the repository root, place all six pinned archives in one local directory and run:

```sh
python3 scripts/reconstruct-third-party.py --archives /path/to/crates --check-vendored
```

This reconstructs in a temporary directory, verifies every result and compares it with the current `third_party` crates. It does not replace them. To retain a verified reconstruction for inspection, choose a **new** directory:

```sh
python3 scripts/reconstruct-third-party.py --archives /path/to/crates --stage /path/to/new-stage
```

For a quick integrity check of the checked-out vendored source and patch inventory, without the original archives or Git patch application, run:

```sh
python3 scripts/reconstruct-third-party.py --verify-vendored-only
```

This quick check does **not** prove that the published archives still reconstruct successfully; run the full command above for that guarantee.

Use `--library gpui` to inspect one crate. Run the focused safety tests with `python3 -B scripts/test_reconstruct_third_party.py`. Python 3.9 or later and Git are required; the default operation works offline. The archive directory may be the extracted `mavplayer-upstream-crates.zip` or a Cargo cache holding the exact pinned files. `--download-missing` explicitly permits fetching only absent archives, with SHA-256 verification before use.

The tool rejects mismatched archive or patch hashes, unsafe paths, nonregular archive entries, duplicate or case-colliding names, unexpected crate roots/identities, inconsistent manifest/series/mode lists, failed Git patch application, missing or extra files, changed bytes and wrong file modes on POSIX. It applies patches without fuzz using `git apply --index`. It never applies a patch to the live vendored tree. Git is called with `core.autocrlf=false`, `core.eol=lf` and `core.safecrlf=true`; `.gitattributes` preserves vendored source and patch bytes during checkout. Souvlaki's own `.gitattributes` also disables text conversion because nested attributes override the root. No line endings or file contents are normalized. Even one CRLF conversion changes the expected SHA-256. Windows cannot reliably report POSIX permission bits, so mode verification is skipped there while byte and path checks remain active. Archive modes are still applied during extraction. The manifest's `file_modes` values are octal; `executable_files` must agree with them.

## Stage an upstream upgrade

Obtain the new published crate and its SHA-256 from an independent trusted source, then stage it in a **new** directory:

```sh
python3 scripts/stage-third-party-upgrade.py \
  --library xattr \
  --archive /path/to/xattr-NEW_VERSION.crate \
  --sha256 EXPECTED_64_CHARACTER_LOWERCASE_HEX \
  --stage /path/to/new-upgrade-stage
```

The staging tool first requires the current vendored library to match the pinned manifest, then verifies the candidate archive, applies every patch in `series` order without fuzz, performs every explicit removal, and writes `upgrade-report.json` beside the staged crate. The report lists changed paths, candidate hashes and modes, upstream VCS metadata and patches applied. POSIX mode analysis is marked unavailable on Windows because its filesystem permission bits are not reliable. A conflicting patch, missing removal, altered current tree or wrong archive hash stops the operation without publishing a stage. It never writes to the live vendored source, `Cargo.toml`, `Cargo.lock` or the manifest. The existing source and Git history remain available for rollback.

Inspect the upstream changes and each patch's purpose before accepting the candidate. A patch failure may mean upstream fixed the issue or merely changed nearby code; decide manually. Review licenses and test all three supported platforms before updating the vendored directory, manifest and lockfile. Do not silently drop a patch or regenerate hashes merely to make a mismatch pass. Run `python3 -B scripts/test_stage_third_party_upgrade.py` for the focused upgrade tests.

## Validation workflow

`.github/workflows/validation.yml` runs the vendored integrity check, focused tool tests and full reconstruction of all six crates on Linux, Windows and both macOS runners before their Rust build steps. Each runner restores an archive cache keyed by platform and manifest, verifies every cached archive's SHA-256, and downloads only missing archives through the crates.io download endpoint. A wrong cached hash fails rather than being silently replaced. The Build and release workflow is unchanged. Local Python tests and reconstruction checks do not establish that the GitHub-hosted jobs have passed; inspect the actual Validation run after pushing.

## Failure and interruption checks

The focused tests cover a removed or altered patch, manifest/series disagreement, wrong file or archive hash, extra/missing/changed files, CRLF changes, wrong POSIX mode, corrupt or unsafe archives, an upstream patch conflict, an altered live vendored tree, and offline operation. They also inject `KeyboardInterrupt` during reconstruction and upgrade staging. A failed or interrupted operation leaves no published stage and does not change the live vendored tree or `Cargo.lock`. A fully verified stage is published by a same-filesystem directory rename. Archive downloads, when explicitly enabled, may leave earlier verified archives in the cache if a later archive fails; partial downloads are removed.

## Maintaining the patch series

1. Start from the exact published `.crate` archive and verify its independent SHA-256. Keep a clean copy of the current vendored directory and inspect `git status` before editing. The crate archive, not an upstream Git checkout, is the baseline; GPUI's published VCS metadata marks its package dirty.
2. For a new local fix, make the smallest reviewed change in the vendored crate. Recreate an isolated Git repository from the pinned archive, apply the existing `series` and explicit removals in order, then commit the new change there and export it with `git format-patch --stdout --binary`. Put the patch under `third_party/patches/NAME/`, add its filename at the end of `series` and `manifest.json` `patches`, and record its SHA-256 in `patches_sha256`. Do not patch an already patched live directory as the reconstruction baseline.
3. If an existing patch changes, regenerate that patch from the same clean archive and replay all later patches. Keep each patch's purpose clear. Update `patches_sha256`, the final `files_sha256`, `file_modes`, `executable_files` and explicit `remove` list only for reviewed changes. Preserve license files and record the reason in the commit.
4. To retire a patch, identify the upstream change that replaces it, verify equivalent behavior on Windows, Linux and macOS, then remove the patch from `series` and the manifest in the same reviewed change. Do not treat a failed hunk as evidence that the fix is upstream. Recompute final fingerprints from the reviewed reconstruction and confirm there are no unexpected files or mode changes.
5. For a new crate version, use `stage-third-party-upgrade.py` first. Review its report and the complete upstream diff, resolve conflicts deliberately, update the vendored crate, `Cargo.toml` and `Cargo.lock` as needed, then update the manifest's version, archive hash, VCS metadata, patches and final file inventory. Run full reconstruction against the new archive and compare it with the live vendored tree. Keep the prior commit available; an isolated upgrade commit can be reverted if validation fails.
6. Run both Python test scripts, the offline reconstruction command, `cargo fmt --check`, release checks/tests and `git diff --check`. Inspect the Validation results on all four runners after pushing. Do not tag a release for a dependency maintenance change.

Manual regression work remains separate from source and CI checks. For GPUI window dragging, confirm ordinary click and double-click behavior, drag without pausing, native title-bar dragging, Snap and multiple monitors on Windows; check Wayland and X11 on Linux and equivalent behavior on macOS. Verify hide/show from tray, activation and idle frame behavior where supported. Mac drag parity and those manual cases are still open until tested on the actual systems.
