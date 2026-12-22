"""Regression tests for folding nightlies into one release."""

import contextlib
import hashlib
import io
from pathlib import Path
import unittest
import zipfile

import nightly_releases as nightlies


def digest(data):
    return hashlib.sha256(data).hexdigest()


class FakeGithub:
    """Releases in memory: {tag: {"prerelease", "body", "files": {name: bytes}}}."""

    repo = "owner/pyroshine"

    def __init__(self):
        self.store = {}
        self.lose_uploads = False

    def publish(self, tag, packages=True):
        # Debian and RPM versions spell a prerelease with `~`.
        version, native = tag[1:], tag[1:].replace("-", "~")
        files = {}
        if packages:
            for name in (f"pyroshine_{native}_amd64.deb", f"pyroshine-{native}.x86_64.rpm",
                         f"pyroshine-{version}-x86_64.pkg.tar.zst", f"pyroshine-{tag}-linux-amd64.tar.zst",
                         "pyroshine-install.sh", "release-validation.json"):
                files[name] = f"{name} of {tag}".encode()
            files["SHA256SUMS"] = "".join(f"{digest(d)}  {n}\n" for n, d in files.items()).encode()
            files = {name.replace("~", "."): data for name, data in files.items()}
        self.store[tag] = {"prerelease": "-" in tag, "body": f"Notes of {tag}\n", "files": files}

    def releases(self):
        return {
            tag: {
                "prerelease": release["prerelease"],
                "body": release["body"],
                "assets": {name: digest(data) for name, data in release["files"].items()},
            }
            for tag, release in self.store.items()
        }

    def source(self, tag):
        return "2026-12-22", f"commit-of-{tag}"

    def download(self, tag, name, directory):
        path = Path(directory) / name
        path.write_bytes(self.store[tag]["files"][name])
        return path

    def upload(self, tag, path):
        if not self.lose_uploads:
            self.store[tag]["files"][path.name] = path.read_bytes()

    def delete_asset(self, tag, name):
        del self.store[tag]["files"][name]

    def set_notes(self, tag, notes_file):
        self.store[tag]["body"] = notes_file.read_text()

    def delete_release(self, tag):
        del self.store[tag]


class NightlyReleaseTests(unittest.TestCase):
    def setUp(self):
        self.github = FakeGithub()

    def publish(self, *tags):
        for tag in tags:
            self.github.publish(tag)

    def tidy(self, tag, **options):
        with contextlib.redirect_stdout(io.StringIO()) as output:
            nightlies.tidy(self.github, tag, attempts=1, **options)
        return output.getvalue()

    def zips(self, tag):
        return sorted(name for name in self.github.store[tag]["files"] if name.endswith(".zip"))

    def test_order(self):
        tags = ["v0.25.1", "v0.26.0-prerelease", "v0.26.0-prerelease.2", "v0.26.0-prerelease.10", "v0.26.0"]
        self.assertEqual(sorted(reversed(tags), key=nightlies.order), tags)

    def test_existing_nightlies_fold_into_the_newest(self):
        self.publish("v0.18.0-prerelease.5", "v0.25.0-prerelease.2", "v0.17.0-beta.15", "v0.25.1")
        self.publish(*(f"v0.26.0-prerelease.{n}" for n in (1, 4, 5, 9)))
        self.tidy("v0.26.0-prerelease.9")
        # Prereleases of earlier stable releases stay.
        self.assertEqual(
            set(self.github.store),
            {"v0.18.0-prerelease.5", "v0.25.0-prerelease.2", "v0.17.0-beta.15", "v0.25.1", "v0.26.0-prerelease.9"},
        )
        self.assertEqual(
            self.zips("v0.26.0-prerelease.9"), [f"pyroshine-0.26.0-prerelease.{n}.zip" for n in (1, 4, 5)]
        )
        notes = self.github.store["v0.26.0-prerelease.9"]["body"]
        self.assertTrue(notes.startswith("Notes of v0.26.0-prerelease.9\n"))
        self.assertIn("releases/download/v0.26.0-prerelease.9/pyroshine-0.26.0-prerelease.4.zip", notes)
        self.assertIn("commit-of-v0.26.0-prerelease.4", notes)

    def test_zip_contents_match_their_checksums(self):
        self.publish("v0.26.0-prerelease.1", "v0.26.0-prerelease.2")
        self.tidy("v0.26.0-prerelease.2")
        data = self.github.store["v0.26.0-prerelease.2"]["files"]["pyroshine-0.26.0-prerelease.1.zip"]
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            files = {Path(name).name: archive.read(name) for name in archive.namelist()}
            self.assertEqual({Path(n).parent.name for n in archive.namelist()}, {"pyroshine-0.26.0-prerelease.1"})
        sums = dict(reversed(line.split("  ")) for line in files.pop("SHA256SUMS").decode().splitlines())
        self.assertEqual(sums, {name: digest(content) for name, content in files.items()})
        self.assertNotIn("pyroshine-install.sh", files)
        self.assertIn("pyroshine_0.26.0~prerelease.1_amd64.deb", files)
        self.assertEqual(len(files), 5)

    def test_zips_move_on_and_the_oldest_drops_off(self):
        first = None
        for number in range(1, 10):
            tag = f"v0.26.0-prerelease.{number}"
            self.publish(tag)
            self.tidy(tag)
            self.assertEqual(set(self.github.store), {tag})
            if number == 6:
                first = self.github.store[tag]["files"]["pyroshine-0.26.0-prerelease.5.zip"]
        self.assertEqual(self.zips(tag), [f"pyroshine-0.26.0-prerelease.{n}.zip" for n in range(4, 9)])
        # Carried over, not built again.
        self.assertEqual(self.github.store[tag]["files"]["pyroshine-0.26.0-prerelease.5.zip"], first)

    def test_running_again_changes_nothing(self):
        self.publish("v0.26.0-prerelease.1", "v0.26.0-prerelease.2")
        self.tidy("v0.26.0-prerelease.2")
        before = self.github.releases()
        self.tidy("v0.26.0-prerelease.2")
        self.assertEqual(self.github.releases(), before)

    def test_fewer_kept_versions_remove_attached_zips(self):
        self.publish(*(f"v0.26.0-prerelease.{n}" for n in range(1, 5)))
        self.tidy("v0.26.0-prerelease.4")
        self.tidy("v0.26.0-prerelease.4", keep=1)
        self.assertEqual(self.zips("v0.26.0-prerelease.4"), ["pyroshine-0.26.0-prerelease.3.zip"])

    def test_a_republished_older_nightly_folds_into_the_newest(self):
        self.publish("v0.26.0-prerelease.8", "v0.26.0-prerelease.9")
        self.tidy("v0.26.0-prerelease.8")
        self.assertEqual(set(self.github.store), {"v0.26.0-prerelease.9"})
        self.assertEqual(self.zips("v0.26.0-prerelease.9"), ["pyroshine-0.26.0-prerelease.8.zip"])

    def test_nothing_is_deleted_when_an_upload_is_missing(self):
        self.publish("v0.26.0-prerelease.1", "v0.26.0-prerelease.2")
        self.github.lose_uploads = True
        with self.assertRaisesRegex(ValueError, "no release was deleted"):
            self.tidy("v0.26.0-prerelease.2")
        self.assertIn("v0.26.0-prerelease.1", self.github.store)

    def test_a_damaged_package_stops_the_fold(self):
        self.publish("v0.26.0-prerelease.1", "v0.26.0-prerelease.2")
        self.github.store["v0.26.0-prerelease.1"]["files"]["pyroshine_0.26.0.prerelease.1_amd64.deb"] = b"damaged"
        with self.assertRaisesRegex(ValueError, "does not match SHA256SUMS"):
            self.tidy("v0.26.0-prerelease.2")
        self.assertIn("v0.26.0-prerelease.1", self.github.store)

    def test_incomplete_releases_are_left_alone(self):
        self.publish("v0.26.0-prerelease.1", "v0.26.0-prerelease.3")
        self.github.publish("v0.26.0-prerelease.2", packages=False)
        self.assertIn("::warning::v0.26.0-prerelease.2", self.tidy("v0.26.0-prerelease.3"))
        self.assertEqual(set(self.github.store), {"v0.26.0-prerelease.2", "v0.26.0-prerelease.3"})
        self.github.publish("v0.26.0-prerelease.4", packages=False)
        with self.assertRaisesRegex(ValueError, "nothing was changed"):
            self.tidy("v0.26.0-prerelease.4")

    def test_a_stable_release_retires_its_nightlies(self):
        self.publish("v0.25.0-prerelease.2", "v0.25.0", "v0.25.1", "v0.25.2-prerelease.1", "v0.26.0-prerelease.3",
                     "v0.26.0", "v0.27.0-prerelease.1")
        self.tidy("v0.26.0")
        self.assertEqual(
            set(self.github.store), {"v0.25.0-prerelease.2", "v0.25.0", "v0.25.1", "v0.26.0", "v0.27.0-prerelease.1"}
        )

    def test_unpublished_and_other_tags_change_nothing(self):
        self.publish("v0.26.0-prerelease.1", "v0.26.0-rc.1")
        before = self.github.releases()
        self.tidy("v0.26.0-rc.1")
        with self.assertRaisesRegex(ValueError, "not published"):
            self.tidy("v0.26.0")
        self.assertEqual(self.github.releases(), before)

    def test_dry_run_changes_nothing(self):
        self.publish("v0.26.0-prerelease.1", "v0.26.0-prerelease.2", "v0.25.1")
        before = self.github.releases()
        self.assertIn("Releases to delete: v0.26.0-prerelease.1", self.tidy("v0.26.0-prerelease.2", dry_run=True))
        self.publish("v0.26.0")
        self.tidy("v0.26.0", dry_run=True)
        del self.github.store["v0.26.0"]
        self.assertEqual(self.github.releases(), before)


if __name__ == "__main__":
    unittest.main()
