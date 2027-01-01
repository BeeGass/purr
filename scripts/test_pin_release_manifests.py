"""Exercise release pinning against private copies of the actual package recipes."""

import json
import shutil
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

if __package__:
    from . import pin_release_manifests as pins
else:
    import pin_release_manifests as pins


class NixFlakeTests(unittest.TestCase):
    def test_remote_flake_has_locked_github_inputs(self):
        flake = Path(__file__).resolve().parents[1] / pins.FLAKE
        source = flake.read_text(encoding="utf-8")
        lock = json.loads(flake.with_suffix(".lock").read_text(encoding="utf-8"))
        nodes = lock["nodes"]
        inputs = nodes[lock["root"]]["inputs"]
        self.assertEqual(set(inputs), {"nixpkgs", "intelMacPkgs"})
        for name, key in inputs.items():
            node = nodes[key]
            original = node["original"]
            url = f"github:{original['owner']}/{original['repo']}/{original['ref']}"
            self.assertIn(f'inputs.{name}.url = "{url}"', source)
            for field in ("type", "owner", "repo"):
                self.assertEqual(node["locked"][field], original[field])
            self.assertRegex(node["locked"]["rev"], r"^[0-9a-f]{40}$")
            self.assertRegex(node["locked"]["narHash"], r"^sha256-[A-Za-z0-9+/]{43}=$")


class ReleasePinsTests(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        repo = Path(__file__).resolve().parents[1]
        for path in pins.MANIFESTS:
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(repo / path, self.root / path)
        self.v = "0.2.1"
        self.sums = {
            name: f"{n:064x}"
            for n, name in enumerate(sorted(pins.artifacts(self.v)), 1)
        }
        self.source = "a" * 64
        self.alpine = "b" * 128
        self.apply()

    def apply(self):
        return pins.pin_all_manifests(
            self.root, self.v, self.sums, self.source, self.alpine
        )

    def verify(self):
        return pins.verify_manifests(self.root, True, self.v)

    def test_typed_targets_and_repeated_pinning(self):
        self.assertEqual(self.verify(), [])
        self.assertEqual(self.apply(), [])
        self.assertEqual(len(self.sums), 29)
        scoop = json.loads((self.root / pins.SCOOP).read_text(encoding="utf-8"))
        for key, arch in (("64bit", "x86_64"), ("arm64", "arm64")):
            directory = f"purr-{self.v}-windows-{arch}"
            target = scoop["architecture"][key]
            self.assertTrue(target["url"].endswith(f"/v{self.v}/{directory}.zip"))
            self.assertEqual(target["hash"], self.sums[directory + ".zip"])
            self.assertEqual(target["extract_dir"], directory)
            winget = (self.root / pins.INSTALLER).read_text(encoding="utf-8")
            self.assertIn(f"RelativeFilePath: {directory}\\purr.exe", winget)

    def test_mismatched_nonzero_checksums_and_versions_are_rejected(self):
        for path, old, wrong in (
            (pins.BREW, self.source, "c" * 64),
            (pins.BREW_BIN, self.sums["purr-0.2.1-macos-arm64.tar.gz"], "d" * 64),
            (pins.SCOOP, "windows-x86_64.zip", "windows-arm64.zip"),
            (pins.INSTALLER, "Architecture: x64", "Architecture: arm64"),
            (pins.INSTALLER, "windows-arm64\\purr.exe", "windows-x86_64\\purr.exe"),
            (pins.LOCALE, "tag/v0.2.1", "tag/v0.2.0"),
            (pins.WINGET, "PackageVersion: 0.2.1", "PackageVersion: 0.2.0"),
            (pins.NIX, "linux-x86_64-musl.tar.gz", "linux-aarch64-musl.tar.gz"),
            (pins.FLAKE, "x86_64-linux", "i386-linux"),
            (pins.ARCH, self.source, "c" * 64),
            (pins.ARCH_BIN, "linux-x86_64.tar.gz", "linux-aarch64.tar.gz"),
            (pins.ALPINE, self.alpine, "c" * 128),
            (pins.RPM, self.source, "f" * 64),
            (pins.COMPOSE, "purr:0.2.1", "purr:0.2.0"),
            (pins.SUMS, self.source, "c" * 64),
            (pins.SOURCE_SUMS, self.alpine, "d" * 128),
            (pins.SUMS, "purr_0.2.1_ppc64el.deb", "purr_0.2.1_ppc64le.deb"),
        ):
            with self.subTest(path=path, field=old):
                file = self.root / path
                original = file.read_text(encoding="utf-8")
                self.assertIn(old, original)
                file.write_text(original.replace(old, wrong, 1), encoding="utf-8")
                self.assertTrue(self.verify(), path)
                file.write_text(original, encoding="utf-8")

    def test_partial_inputs_cannot_rewrite_any_recipe(self):
        old = (self.root / pins.BREW).read_bytes()
        self.source = "6" * 64
        self.sums.pop("install-transition.sh")
        with self.assertRaisesRegex(ValueError, "install-transition.sh"):
            self.apply()
        self.assertEqual((self.root / pins.BREW).read_bytes(), old)

    def test_checksum_lines_are_unambiguous(self):
        valid = f"{self.source}  example.zip\n"
        self.assertEqual(pins.parse_sha256sums(valid), {"example.zip": self.source})
        for bad in (
            valid + valid,
            valid.replace("example.zip", "./example.zip"),
            valid.replace("example.zip", "wrong extra"),
            valid.replace(self.source, "0" * 64),
            valid.replace(self.source, "bad"),
        ):
            with self.subTest(line=bad), self.assertRaises(ValueError):
                pins.parse_sha256sums(bad)

    def test_workspace_defaults_for_writes_and_ledger_defaults_for_reads(self):
        version = "1.2.3"
        (self.root / "Cargo.toml").write_text(
            f'[workspace.package]\nversion = "{version}"\n', encoding="utf-8"
        )
        self.assertEqual(pins.verify_manifests(self.root, True), [])
        self.assertTrue(pins.verify_manifests(self.root, True, version))
        ledger = self.root / "published.txt"
        ledger.write_text(
            "".join(
                f"{n:064x}  {name}\n"
                for n, name in enumerate(sorted(pins.artifacts(version)), 1)
            ),
            encoding="utf-8",
        )
        result = subprocess.run(
            [
                sys.executable,
                "-B",
                pins.__file__,
                "--root",
                str(self.root),
                "--sha256sums",
                str(ledger),
                "--source-sha256",
                self.source,
                "--source-sha512",
                self.alpine,
                "--verify-no-unpinned",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(pins.verify_manifests(self.root, True, version), [])
        self.assertTrue(self.verify())


if __name__ == "__main__":
    unittest.main()
