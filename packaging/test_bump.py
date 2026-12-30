"""Tests for bump.py: python -m unittest discover packaging

Intent: a wrong checksum or a skipped file must never reach a package manager.
Constraints: works on a copy of the real package files; never writes into the repo.
Boundary conditions: covers re-runs, missing checksums, odd versions and near-miss versions.
"""

import json
import shutil
import tempfile
import unittest
from datetime import date
from pathlib import Path

import bump

HERE = Path(__file__).parent
TARGETS = {
    "x86_64-pc-windows-msvc.zip": "a",
    "aarch64-pc-windows-msvc.zip": "b",
    "x86_64-apple-darwin.tar.gz": "c",
    "aarch64-apple-darwin.tar.gz": "d",
    "x86_64-unknown-linux-musl.tar.gz": "e",
    "aarch64-unknown-linux-musl.tar.gz": "f",
}


def hashes(version: str) -> dict[str, str]:
    """Intent: made-up checksums, a different one per file.
    Constraints: 64 hex digits each.
    Boundary conditions: none, the targets are fixed.
    """
    return {f"hc-tui-v{version}-{target}": digit * 64 for target, digit in TARGETS.items()}


class BumpTest(unittest.TestCase):
    """Intent: check plan() on a copy of the real files.
    Constraints: each test gets its own temporary copy.
    Boundary conditions: the copy is removed even when a test fails.
    """

    def setUp(self):
        """Intent: copy the package files. Constraints: temporary folder only.
        Boundary conditions: cleanup is registered before the copy."""
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name) / "packaging"
        shutil.copytree(HERE, self.root)

    def plan(self, version="9.8.7", known=None):
        """Intent: plan with defaults. Constraints: writes nothing.
        Boundary conditions: `known` replaces the full checksum list."""
        return bump.plan(self.root, version, known or hashes(version), date(2027, 1, 15))

    def test_every_file_gets_its_own_checksum(self):
        """Intent: URL and checksum always match. Constraints: all three formats.
        Boundary conditions: winget checksums stay upper case."""
        files = {path.name: text for path, text in self.plan().items()}
        self.assertEqual(len(files), 5)
        scoop = json.loads(files["hc-tui.json"])
        self.assertEqual(scoop["version"], "9.8.7")
        self.assertEqual(scoop["architecture"]["64bit"]["hash"], "a" * 64)
        self.assertEqual(scoop["architecture"]["arm64"]["hash"], "b" * 64)
        for digit in "cdef":
            self.assertEqual(files["hc-tui.rb"].count(digit * 64), 1)
        installer = files["BTL00.hc-tui.installer.yaml"]
        self.assertIn("InstallerSha256: " + "A" * 64, installer)
        self.assertIn("ReleaseDate: 2027-01-15", installer)
        self.assertIn("ManifestVersion: 1.28.0", installer)

    def test_no_trace_of_the_old_version(self):
        """Intent: nothing is left behind. Constraints: checks every planned file.
        Boundary conditions: none, the old version comes from the Scoop file."""
        old = json.loads((self.root / "scoop/hc-tui.json").read_text("utf-8"))["version"]
        for path, text in self.plan().items():
            self.assertNotIn(old, text, path.name)

    def test_same_version_changes_nothing(self):
        """Intent: safe re-runs. Constraints: plan twice from written files.
        Boundary conditions: old version equals new version."""
        first = self.plan()
        for path, text in first.items():
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(text.encode("utf-8"))
        self.assertEqual(self.plan(), first)

    def test_missing_checksum_stops(self):
        """Intent: never publish a stale checksum. Constraints: one file missing.
        Boundary conditions: raises before anything is written."""
        known = hashes("9.8.7")
        del known["hc-tui-v9.8.7-aarch64-apple-darwin.tar.gz"]
        with self.assertRaisesRegex(ValueError, "no checksum for"):
            self.plan(known=known)

    def test_odd_versions_are_refused(self):
        """Intent: pre-releases stay out of package managers. Constraints: X.Y.Z only.
        Boundary conditions: empty, prefixed and suffixed versions."""
        for version in ("", "v1.0.6", "1.0.6-rc1", "1.0"):
            with self.assertRaisesRegex(ValueError, "must look like"):
                self.plan(version, hashes("1.0.6"))

    def test_similar_numbers_stay(self):
        """Intent: 1.0.5 must not match inside 11.0.5 or 1.0.50. Constraints: pure text.
        Boundary conditions: a sentence's full stop after the version is fine."""
        text = "11.0.5 1.0.50 1.0.5.1 v1.0.5- 1.0.5."
        self.assertEqual(bump.retarget(text, "1.0.5", "2.0.0", {}), "11.0.5 1.0.50 1.0.5.1 v2.0.0- 2.0.0.")

    def test_checksum_files(self):
        """Intent: read both layouts the release builds. Constraints: Windows and shasum.
        Boundary conditions: CRLF is accepted; rubbish and an empty folder are refused."""
        folder = self.root / "sums"
        folder.mkdir()
        with self.assertRaisesRegex(ValueError, "no .sha256"):
            bump.read_hashes(folder)
        (folder / "a.zip.sha256").write_bytes(b"AB" * 32 + b"  a.zip\r\n")
        self.assertEqual(bump.read_hashes(folder), {"a.zip": "ab" * 32})
        (folder / "b.zip.sha256").write_bytes(b"not a hash")
        with self.assertRaisesRegex(ValueError, "not a checksum"):
            bump.read_hashes(folder)


if __name__ == "__main__":
    unittest.main()
