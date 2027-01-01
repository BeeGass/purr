"""Release-page and asset checks run before pushing a tag."""

import hashlib
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

import release_notes as release


class ReleaseNotesTests(unittest.TestCase):
    def setUp(self):
        self.v = release.version()
        self.changes = release.read("CHANGELOG.md")
        self.template = release.read("packaging/release-notes.md")

    def render(self, changes=None, template=None):
        return release.render(
            self.v,
            self.changes if changes is None else changes,
            self.template if template is None else template,
            "https://github.com/BeeGass/purr/actions/runs/1",
        )

    def test_page_is_bound_to_the_release(self):
        page = self.render()
        self.assertTrue(page.startswith(f"# purr v{self.v} — "))
        self.assertIn(f"/blob/v{self.v}/docs/", page)
        self.assertIn(f"/releases/download/v{self.v}/SHA256SUMS", page)
        self.assertNotIn("](docs/", page)
        self.assertNotIn("/main/", page)
        self.assertNotIn("{{", page)
        previous = self.changes.split("\n## ")[2].split()[0]
        self.assertIn(f"/compare/v{previous}...v{self.v}", page)
        self.assertNotIn(f"## {previous} (", page)

    def test_missing_or_ambiguous_notes_are_rejected(self):
        for text in (
            "",
            self.changes + self.changes,
            self.changes.replace(self.v, "9.9.9"),
        ):
            with self.subTest(text=text[:40]), self.assertRaises(ValueError):
                self.render(changes=text)
        with self.assertRaises(ValueError):
            self.render(template=self.template.replace("install.sh)", "missing.sh)"))
        with self.assertRaises(ValueError):
            self.render(template=self.template.replace("{{changes}}", ""))

    def test_installation_paths_and_container_tag(self):
        page = self.render()
        for platform in ("Ubuntu", "NixOS", "macOS", "Windows with WSL 2", "Docker"):
            with self.subTest(platform=platform):
                self.assertIn(f"| {platform}", page)
        image = f"ghcr.io/beegass/purr:{self.v}"
        self.assertIn(f"docker pull {image}\n", page)
        self.assertIn(f"docker run --rm {image} purr version\n", page)
        self.assertIn("github:BeeGass/purr/main?dir=packaging/nix#purr", page)
        for name in release.artifacts(self.v):
            if name.endswith((".deb", "-musl.tar.gz")):
                with self.subTest(name=name):
                    self.assertIn(f"/releases/download/v{self.v}/{name})", page)

    def test_payload_requires_each_platform_and_installer(self):
        with TemporaryDirectory() as tmp:
            directory = Path(tmp)
            names = release.artifacts(self.v)
            self.assertEqual(len(names), 29)
            for name in names:
                (directory / name).write_bytes(b"package")
            release.verify_dist(directory, self.v)
            for name in names:
                (directory / name).unlink()
                with self.subTest(name=name), self.assertRaises(ValueError):
                    release.verify_dist(directory, self.v)
                (directory / name).write_bytes(b"package")
            (directory / "unexpected").touch()
            with self.assertRaises(ValueError):
                release.verify_dist(directory, self.v)
            (directory / "unexpected").unlink()
            (directory / "install.sh").write_bytes(b"")
            with self.assertRaises(ValueError):
                release.verify_dist(directory, self.v)

    def test_ledger_covers_all_and_only_the_payload(self):
        with TemporaryDirectory() as tmp:
            directory = Path(tmp)
            ledger = directory / "SHA256SUMS"
            rows = []
            for name in sorted(release.artifacts(self.v)):
                data = name.encode()
                (directory / name).write_bytes(data)
                rows.append(f"{hashlib.sha256(data).hexdigest()}  {name}\n")
            ledger.write_text("".join(rows), encoding="utf-8")
            release.verify_dist(directory, self.v)
            for invalid in ([], rows[1:], rows + rows[:1], rows[1:] + rows[1:2]):
                ledger.write_text("".join(invalid), encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "SHA256SUMS"):
                    release.verify_dist(directory, self.v)
            ledger.write_text("".join(rows), encoding="utf-8")
            (directory / "install.sh").write_bytes(b"changed")
            with self.assertRaisesRegex(ValueError, "SHA256SUMS"):
                release.verify_dist(directory, self.v)


if __name__ == "__main__":
    unittest.main()
