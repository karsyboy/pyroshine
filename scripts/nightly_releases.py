#!/usr/bin/env python3
"""Keep one nightly on the releases page, with the previous builds attached as zips.

The release workflow runs this after it publishes a release:

- After a nightly (`vX.Y.Z-prerelease[.N]`), the packages of the nightlies
  before it are attached to the newest one, one `pyroshine-<version>.zip` per
  version, and their own releases are deleted.
- After a stable release, the nightlies that led to it are deleted.

Only nightlies newer than the stable release before them are touched. Git tags
are always kept: they number the next nightly and allow a rebuild. A release is
deleted only after its zip is on the newest nightly with a matching checksum.

Uses the GitHub CLI and otherwise only the Python standard library.
"""

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import zipfile

NIGHTLY = re.compile(r"v(\d+)\.(\d+)\.(\d+)-prerelease(?:\.(\d+))?")
STABLE = re.compile(r"v(\d+)\.(\d+)\.(\d+)")
ZIP = re.compile(r"pyroshine-(\d+\.\d+\.\d+-prerelease(?:\.\d+)?)\.zip")
SUMS = "SHA256SUMS"
# Not zipped: it installs from its version's own release, which is deleted.
INSTALLER = "pyroshine-install.sh"
NOTES_MARK = "<!-- previous nightlies -->"


def order(tag):
    """Sort key of a release tag: a nightly comes before the stable release of its version."""
    if match := NIGHTLY.fullmatch(tag):
        return (*map(int, match.groups()[:3]), 0, int(match[4] or 0))
    if match := STABLE.fullmatch(tag):
        return (*map(int, match.groups()), 1, 0)
    raise ValueError(f"Not a stable or nightly tag: {tag}")


def zip_name(tag):
    return f"pyroshine-{tag[1:]}.zip"


def asset_name(name):
    """GitHub's name for an uploaded file, where a `~` becomes `.` (SHA256SUMS up to v0.26.0-prerelease.9 has the `~`)."""
    return name.replace("~", ".")


def sha256(path):
    with open(path, "rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


class Github:
    """The releases of one repository, through the GitHub CLI."""

    def __init__(self, repo):
        self.repo = repo

    def gh(self, *args):
        return subprocess.run(["gh", *args], check=True, stdout=subprocess.PIPE, text=True).stdout

    def releases(self):
        """Published releases by tag; assets map each complete file's name to its SHA-256."""
        pages = json.loads(self.gh("api", "--paginate", "--slurp", f"repos/{self.repo}/releases?per_page=100"))
        return {
            release["tag_name"]: {
                "prerelease": release["prerelease"],
                "body": release["body"] or "",
                "assets": {
                    asset["name"]: (asset.get("digest") or "").removeprefix("sha256:")
                    for asset in release["assets"]
                    if asset["state"] == "uploaded"
                },
            }
            for page in pages
            for release in page
            if not release["draft"]
        }

    def source(self, tag):
        """The build date of a tag and the commit it was built from."""
        commit = json.loads(self.gh("api", f"repos/{self.repo}/commits/{tag}"))
        built_from = re.search(r"^Built from dev ([0-9a-f]{40})\.$", commit["commit"]["message"], re.MULTILINE)
        return commit["commit"]["committer"]["date"][:10], built_from[1] if built_from else commit["sha"]

    def download(self, tag, name, directory):
        self.gh("release", "download", tag, "-R", self.repo, "--pattern", name, "--dir", str(directory), "--clobber")
        return Path(directory) / name

    def upload(self, tag, path):
        self.gh("release", "upload", tag, str(path), "-R", self.repo, "--clobber")

    def delete_asset(self, tag, name):
        self.gh("release", "delete-asset", tag, name, "-R", self.repo, "--yes")

    def set_notes(self, tag, notes_file):
        self.gh("release", "edit", tag, "-R", self.repo, "--notes-file", str(notes_file))

    def delete_release(self, tag):
        # Without --cleanup-tag, the Git tag stays.
        self.gh("release", "delete", tag, "-R", self.repo, "--yes")


def make_zip(github, tag, work):
    """Zip the packages of a release, each checked against its SHA256SUMS."""
    directory = work / tag
    directory.mkdir()
    sums = {}
    for line in github.download(tag, SUMS, directory).read_text().splitlines():
        digest, name = line.split(maxsplit=1)
        sums[name.removeprefix("*").removeprefix("./")] = digest
    sums.pop(INSTALLER, None)
    for name, digest in sums.items():
        if Path(name).name != name:
            raise ValueError(f"{tag}: unexpected file name in {SUMS}: {name}")
        path = github.download(tag, asset_name(name), directory)
        if sha256(path) != digest:
            raise ValueError(f"{tag}: {name} does not match {SUMS}.")
        path.rename(directory / name)
    # Only the files in the zip, so `sha256sum -c SHA256SUMS` passes in it.
    (directory / SUMS).write_text("".join(f"{digest}  {name}\n" for name, digest in sums.items()))
    path = work / zip_name(tag)
    # The packages are compressed already.
    with zipfile.ZipFile(path, "w", zipfile.ZIP_STORED) as archive:
        for name in [*sums, SUMS]:
            archive.write(directory / name, f"pyroshine-{tag[1:]}/{name}")
    return path


def is_complete(release):
    names = release["assets"]
    return SUMS in names and all(any(name.endswith(end) for name in names) for end in (".deb", ".rpm", ".pkg.tar.zst"))


def notes_with_previous(github, body, newest, tags):
    """The release notes with the list of attached builds, replacing an earlier list."""
    body = body.partition(NOTES_MARK)[0].rstrip()
    if not tags:
        return body + "\n"
    rows = []
    for tag in tags:
        date, commit = github.source(tag)
        link = f"https://github.com/{github.repo}/releases/download/{newest}/{zip_name(tag)}"
        rows.append(f"| [{tag[1:]}]({link}) | {date} | {commit} |")
    guide = f"https://github.com/{github.repo}/blob/{newest}/docs/INSTALLATION.md#roll-back-a-nightly"
    return (
        f"{body}\n\n{NOTES_MARK}\n## Previous nightlies\n\n"
        f"Each zip holds that build's packages. See [how to roll back]({guide}).\n\n"
        "| Version | Built | Commit |\n| --- | --- | --- |\n" + "\n".join(rows) + "\n"
    )


def fold(github, releases, keep, dry_run):
    """Attach the previous nightlies to the newest one and delete their releases."""
    stable = max((order(tag) for tag in releases if STABLE.fullmatch(tag)), default=())
    nightlies = sorted((t for t in releases if NIGHTLY.fullmatch(t) and order(t) > stable), key=order, reverse=True)
    if not nightlies:
        print("No nightly is newer than the latest stable release.")
        return
    newest, older = nightlies[0], nightlies[1:]
    attached = releases[newest]["assets"]
    if not is_complete(releases[newest]):
        raise ValueError(f"{newest} is missing packages, so nothing was changed.")
    for tag in [t for t in older if not is_complete(releases[t])]:
        print(f"::warning::{tag} is missing packages; its release was left alone.")
        older.remove(tag)

    # Where each version can come from: a zip that exists already, or its own release.
    sources = {tag: None for tag in older}
    for holder in reversed(nightlies):
        for name in releases[holder]["assets"]:
            if match := ZIP.fullmatch(name):
                tag = "v" + match[1]
                if stable < order(tag) < order(newest):
                    sources[tag] = holder
    ordered = sorted(sources, key=order, reverse=True)
    wanted, dropped = ordered[:keep], ordered[keep:]
    print(f"Newest nightly: {newest}")
    print(f"Attached as zips: {', '.join(wanted) or 'none'}")
    print(f"Releases to delete: {', '.join(older) or 'none'}")
    if dry_run:
        return

    expected = {}
    for tag in wanted:
        name = zip_name(tag)
        if name in attached:
            expected[name] = attached[name]
            continue
        # One version at a time: the runner's disk holds one build's files.
        with tempfile.TemporaryDirectory() as work:
            holder = sources[tag]
            path = github.download(holder, name, work) if holder else make_zip(github, tag, Path(work))
            expected[name] = sha256(path)
            github.upload(newest, path)
        print(f"Attached {name}")

    now = github.releases()[newest]
    for name, digest in expected.items():
        if now["assets"].get(name) != digest:
            raise ValueError(f"{name} is not on {newest} with the expected checksum; no release was deleted.")
    with tempfile.TemporaryDirectory() as work:
        notes = Path(work) / "notes.md"
        notes.write_text(notes_with_previous(github, now["body"], newest, wanted))
        github.set_notes(newest, notes)

    for tag in dropped:
        if zip_name(tag) in attached:
            github.delete_asset(newest, zip_name(tag))
            print(f"Removed {zip_name(tag)}")
    for tag in older:
        github.delete_release(tag)
        print(f"Deleted the release of {tag}")


def retire(github, releases, stable, dry_run):
    """Delete the nightlies that led to a stable release."""
    previous = max((order(t) for t in releases if STABLE.fullmatch(t) and order(t) < order(stable)), default=())
    tags = sorted((t for t in releases if NIGHTLY.fullmatch(t) and previous < order(t) < order(stable)), key=order)
    print(f"Releases to delete: {', '.join(tags) or 'none'}")
    for tag in [] if dry_run else tags:
        github.delete_release(tag)
        print(f"Deleted the release of {tag}")


def tidy(github, tag, keep=5, dry_run=False, attempts=6, wait=10):
    """Tidy the releases page after `tag` was published."""
    if not (NIGHTLY.fullmatch(tag) or STABLE.fullmatch(tag)):
        print(f"{tag} is neither a stable release nor a nightly; nothing to do.")
        return
    # The list can lag behind a release that was just published.
    for attempt in range(attempts):
        releases = github.releases()
        if tag in releases:
            break
        if attempt + 1 < attempts:
            time.sleep(wait)
    else:
        raise ValueError(f"{tag} is not published, so nothing was changed.")
    # Never trust the name alone.
    if releases[tag]["prerelease"] != bool(NIGHTLY.fullmatch(tag)):
        raise ValueError(f"{tag} is published on the wrong channel, so nothing was changed.")
    if NIGHTLY.fullmatch(tag):
        fold(github, releases, keep, dry_run)
    else:
        retire(github, releases, tag, dry_run)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--repo", required=True, help="GitHub repository (owner/name)")
    parser.add_argument("--tag", required=True, help="The release that was just published")
    parser.add_argument("--keep", type=int, default=5, help="Previous nightlies to keep as zips (default: 5)")
    parser.add_argument("--dry-run", action="store_true", help="Print what would change and change nothing")
    args = parser.parse_args()
    if args.keep < 0:
        parser.error("--keep must not be negative")
    try:
        tidy(Github(args.repo), args.tag, args.keep, args.dry_run)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
