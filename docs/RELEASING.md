# Releasing

This guide is for the maintainer. Merging into `dev` publishes a nightly;
merging `dev` into `main` publishes a stable release. Both happen automatically.

## Stable release

1. **Set the version.** `dev` carries the version being developed. If it is
   still the last release, raise `[workspace.package].version` in `Cargo.toml`,
   then copy it to the other files:

   ```sh
   python3 scripts/changelog.py sync-versions
   ```

   Do this in a pull request to `dev` as soon as the next version is decided.
   Never edit the other copies by hand.

2. **Prepare the changelog.** On a branch from `dev`, move the **Unreleased**
   notes into a dated entry and check the result (Python 3.11 or newer):

   ```sh
   python3 scripts/changelog.py prepare --date YYYY-MM-DD
   python3 scripts/changelog.py check
   ```

   Merge it into `dev`. To see the release notes as they will be published, run
   `python3 scripts/changelog.py notes --tag vX.Y.Z`.

3. **Test the release candidate.** That merge builds one more nightly. Install
   it and stream from it. Run the [hardware tests](TESTING.md#hardware-tests)
   and the [reconnect checks](reconnect-validation.md) that the changes call
   for. A check that did not run is not a pass.

4. **Open a pull request from `dev` to `main`.** Its **Changelog** check names
   the release that merging will publish. It fails when the version is already
   released or lower than the latest release, when the changelog entry is
   missing, or when notes are still under **Unreleased**.

5. **Merge it with a merge commit. This publishes the release.** Do not squash
   or rebase: `main` would get different commits than `dev`, and the next release
   would conflict. Never delete `dev`.

6. **Check the result.** The [Stable release](../.github/workflows/stable.yaml)
   workflow must succeed, and the GitHub release must have its files attached.
   Test an upgrade from the previous release.

## Nightlies

Every merge into `dev` builds `vX.Y.Z-prerelease.N`, where `X.Y.Z` is the version
on `dev`, or the next patch version if that one is already released. The
[Nightly](../.github/workflows/nightly.yaml) workflow writes the version and
notes to a commit that only the tag points to, so there is nothing to edit on
`dev`.

- Several merges during one build share the next nightly.
- To build `dev` again, run the workflow by hand on `dev`.
- The releases page shows only the newest nightly. The previous five are attached
  to it as one zip each, and a stable release removes the nightlies that led to
  it. The tags stay, so any version can be built again.
- A failed build keeps its number. Re-run its failed jobs to publish it, or let
  the next nightly take the next number.

## What the release workflow does

Nightlies and stable releases both run the
[release workflow](../.github/workflows/release.yaml) on the tagged commit. It
runs the checks beside the build and publishes only if all of them pass. The
release contains:

- the Debian, RPM and Arch packages;
- the portable x86_64 archive and the install script;
- `release-validation.json`, which records the commit, toolchain and test results;
- `SHA256SUMS`.

The packages are defined in [`nfpm.yaml`](../nfpm.yaml) and [`dist/`](../dist/).
Keep the archive, the install script and Nix in step when you change a file
there.

Publishing uses the GitHub `release` environment. It waits for approval only if
that environment has required reviewers.

To test a change to the workflow, run it by hand from your branch with an
existing tag and `dry_run`: it checks and builds everything but publishes
nothing. Compiled dependencies come from the Actions cache; delete the
repository's caches to build everything from source.

### Tidying nightlies

The **Tidy nightlies** job runs [`scripts/nightly_releases.py`](../scripts/nightly_releases.py)
after publishing. It deletes an older nightly's release only once its zip is
attached to the newest nightly and its checksum matches. If the job fails, re-run
it; the release itself is already published. To see what it would do:

```sh
python3 scripts/nightly_releases.py --repo karsyboy/pyroshine --tag vX.Y.Z-prerelease.N --dry-run
```

### Pacman repository

After publishing, the workflow starts **Publish** in
[`pyrowave-packages`](https://github.com/karsyboy/pyrowave-packages), which
updates `pyroshine-bin` (stable) or `pyroshine-prerelease-bin` (newest release,
nightlies included). If that job fails, run **Publish** there by hand.

It needs the `PACKAGES_DISPATCH_TOKEN` secret: a fine-grained token for
`pyrowave-packages` only, with **Actions: Read and write**. When you change the
`archlinux` dependencies in `nfpm.yaml`, change both PKGBUILDs there too.

## How long upgrade code is kept

Code that reads an older form (a setting's former name, a file of an older
version, a command line option that does nothing any more) is kept by these
rules:

1. **Never in a stable release.** Code for names or files that only nightlies
   wrote is removed before the next stable release. At least one nightly
   converts them before the reader goes, and its pull request says so.
2. **Written by a stable release.** The reader stays for two stable minor
   releases after the one with the new form, and for at least 90 days, whichever
   is longer. A setting, option or command that will go is named under
   **Deprecated** in the changelog of the release before.
3. **Access is never widened by a deadline.** Pairings, permissions, a client's
   profiles, profile folders, the server's certificate and application IDs are
   converted at the start. A reader of them goes only when what the server no
   longer understands is refused, never when it would give a client more.
4. **Going back** is supported to the stable minor release before. Code for
   older ones is removed.
5. **Clients.** A protocol path stays while a released Nightjar or Moonlight
   uses it. For any other client, the document that promises support names it.
6. **Marked.** Every such piece of code has the comment
   `UPGRADE: from <version>, remove in <version>`, so that
   `git grep -n 'UPGRADE:'` lists what is due. Before a stable release, run it
   and remove what names that release.

Releases alone are not a measure here, because two can be days apart, and days
alone are not, because a quiet quarter would end support without a release in
between. So both have to pass.

## Release by hand

If the tag job fails, push the tag yourself. A stable tag must be on `main`:

```sh
git switch main && git pull --ff-only
git tag -a vX.Y.Z -m "Pyroshine vX.Y.Z"
git push origin vX.Y.Z
```

For a prerelease from another branch, set the version to `X.Y.Z-prerelease.N`,
run `sync-versions` and `prepare` on that branch, then tag and push it the same
way. It joins the nightlies on the releases page. Other suffixes, such as
`v1.2.3-rc.1`, are built too but do not reach the pacman repository.
