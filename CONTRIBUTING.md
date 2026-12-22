# Contributing to Pyroshine

Bug fixes, documentation improvements, and focused features are welcome. For bug
reports, include the Pyroshine version, distribution, GPU and driver, client and
codec, reproduction steps, healthcheck results, and relevant service logs.
Remove pairing credentials and other private data before sharing logs.

Keep changes focused and explain the resulting behavior and validation in your
pull request. Preserve upstream license notices and the internal `moonshine`
names used by crates, configuration, state, and environment variables. The public packaged command and service are named `pyroshine`.

## Branches and pull requests

Two branches are permanent:

| Branch | Holds | Builds |
| --- | --- | --- |
| `dev` | Merged work that is being tested | A nightly prerelease for every merge |
| `main` | Tested work only | A stable release for every merge of `dev` |

Every change takes the same path, including dependency updates and changes
brought in from upstream Moonshine, Pixelforge or PyroWave:

1. Create a feature branch from `dev`.
2. Open a pull request against `dev`, the default branch.
3. Merge it once CI passes. The merge builds a [nightly](#nightlies-and-prereleases).
4. Test the nightly. Fix what it shows with further pull requests to `dev`.
5. When `dev` is ready, prepare the release on it and open a pull request from
   `dev` to `main`.
6. Merge it. The merge [publishes the stable release](#publishing-a-release).

Merge `dev` into `main` with a **merge commit**. A squash or rebase gives `main`
different commits than `dev`, and the next release pull request conflicts with
them. Delete a feature branch after its merge; never delete `dev`.

## Manually building the app

Run the following from the repository root. Install a current stable Rust
toolchain with Cargo (the workspace uses Rust edition 2024), Git, and the native
build dependencies. On Debian/Ubuntu, the CI dependency set is:

```sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  build-essential clang cmake dbus libclang-dev \
  libdrm-dev libgbm-dev libopus-dev libwayland-dev \
  libpipewire-0.3-dev libspa-0.2-dev libpulse-dev \
  libxkbcommon-dev pkg-config
```

`dbus` provides the `dbus-daemon` the management-interface tests start on a
private bus. Other distributions need the corresponding development packages. At runtime,
the host also needs bubblewrap, dbus-daemon, Xwayland, and working Vulkan/GPU
drivers. Systemd provides the packaged service and delegated sandbox user
manager; a host user login or session bus is not required. Nix users can use
`nix develop` for the build environment; see the [NixOS guide](docs/NIXOS.md).

Build the pinned PyroWave library and Rust workspace:

```sh
./scripts/build-pyrowave.sh /tmp/pyrowave-src /tmp/pyrowave-install
cargo build --locked --release --workspace
```

The helper downloads the pinned sources, verifies transitive revisions, runs
packet validation, and installs the library to the given prefix. See
[PyroWave dependency maintenance](docs/PYROWAVE.md#pinned-dependency) before changing pins.

Build outputs:

| Artifact | Purpose |
| --- | --- |
| `target/release/moonshine` | Server; installed as `pyroshine` |
| `target/release/moonshine-bench` | Developer benchmark utility |
| `/tmp/pyrowave-install/lib/libpyrowave-shared.so.1` | Optional PyroWave backend |

With any server using the same ports stopped, explicitly select the built
PyroWave library for a local healthcheck:

```sh
MOONSHINE_PYROWAVE_LIBRARY=/tmp/pyrowave-install/lib/libpyrowave-shared.so.1 \
  ./target/release/moonshine healthcheck
```

The server binary includes the desktop tray (`src/tray/`, run as `moonshine
tray`); it links no GUI toolkit. The web interface's files are built separately
with Node.js (`cd web && npm ci && npm run build`); point a local server at
them with `MOONSHINE_WEB_ROOT=$PWD/web/dist`. See [web/README.md](web/README.md).

A successful compile alone does not install device rules.
Use the installation steps below before validating streaming. When the optional
PyroWave library cannot load or has the wrong C API version, conventional codecs
remain available.

## Vendored dependency maintenance

Pixelforge and PyroWave use the same pinned-source and numbered-patch
workflow. See [vendor maintenance](vendor/README.md) before editing patches or
updating upstream pins. CI checks both trees and their pins for drift.

## Manual installation and upgrade

These instructions install local build outputs into the same system paths used
by native packages. Use this layout for a manually maintained installation on a
writable Linux system. For SteamOS use the [install script](docs/INSTALLATION.md#install-script-and-steamos).
Avoid mixing this layout with a package-managed or `/opt/pyroshine` installation:
package upgrades can overwrite local artifacts, and `/etc` units can take precedence over the files installed here. Choose one method
and remove the old integration with its original package manager or installer
when changing methods.

Before upgrading, end active streams and back up the streaming user's config,
certificates, and pairing state (`~/.config/moonshine` and
`~/.local/share/moonshine` by default). Retain the previous binaries and libraries
if you need to roll back. Build the new revision first, then stop the service:

```sh
sudo systemctl stop "pyroshine@$USER"
```

On a first install there may be no unit to stop. From the repository root,
install the artifacts and integration files:

```sh
sudo install -Dm755 target/release/moonshine /usr/bin/pyroshine
sudo install -Dm755 dist/start-pyroshine.sh /usr/bin/start-pyroshine.sh
sudo install -Dm755 dist/pyroshine-gamescope /usr/bin/pyroshine-gamescope
sudo install -Dm644 dist/pyroshine-desktop-guard.service /usr/lib/systemd/user/pyroshine-desktop-guard.service
sudo install -Dm755 /tmp/pyrowave-install/lib/libpyrowave-shared.so.1 /usr/lib/libpyrowave-shared.so.1
sudo install -Dm644 dist/pyroshine@.service /usr/lib/systemd/system/pyroshine@.service
sudo install -Dm644 dist/60-pyroshine.rules /usr/lib/udev/rules.d/60-pyroshine.rules
sudo install -Dm644 dist/72-pyroshine-isolation.rules /usr/lib/udev/rules.d/72-pyroshine-isolation.rules
sudo install -Dm644 dist/pyroshine-modules.conf /usr/lib/modules-load.d/pyroshine.conf
sudo install -Dm644 dist/pyroshine-sysusers.conf /usr/lib/sysusers.d/pyroshine.conf
sudo install -Dm644 dist/50-pyroshine-inhibit-sleep.rules /usr/share/polkit-1/rules.d/50-pyroshine-inhibit-sleep.rules
sudo install -Dm644 dist/pyroshine.desktop /usr/share/applications/pyroshine.desktop
sudo rm -rf /usr/share/pyroshine/web
sudo mkdir -p /usr/share/pyroshine
sudo cp -R web/dist /usr/share/pyroshine/web
sudo install -Dm644 LICENSE /usr/share/licenses/pyroshine/LICENSE
sudo ldconfig
sudo systemd-sysusers
sudo systemctl daemon-reload
sudo udevadm control --reload
sudo udevadm trigger
sudo modprobe uinput
sudo modprobe uhid
sudo modprobe cuse
sudo systemctl reload-or-restart polkit.service
```

The web files come from `cd web && npm ci && npm run build`. On Ubuntu 23.10
and newer, the application sandbox also needs the AppArmor profile:

```sh
sudo install -Dm644 dist/pyroshine.apparmor /etc/apparmor.d/pyroshine
sudo apparmor_parser -r -W /etc/apparmor.d/pyroshine
```

If `/usr/lib` is outside your loader's search path, install PyroWave in your
distribution's library directory and run `ldconfig`, or set
`MOONSHINE_PYROWAVE_LIBRARY` to the installed library path in the service environment.

For headless gamepad access:

```sh
sudo usermod -aG input "$USER"
```

Log out and back in after changing group membership. The service grants the
`pyroshine` group for sleep inhibition; direct binary launches need that group
in the user's own membership. If your home is outside `/home/<user>`, update the
[service config path](docs/CONFIGURATION.md#file-location-and-loading) before starting.

Check the installed build while the service is stopped (the healthcheck binds
ports), then start it. Fix fatal check failures first:

```sh
pyroshine --version
pyroshine "$HOME/.config/moonshine/config.toml" healthcheck
sudo systemctl enable --now "pyroshine@$USER"
systemctl status "pyroshine@$USER"
journalctl -u "pyroshine@$USER" -e
```

Look for **Pyroshine is ready and waiting for connections.** in the latest
startup log. Use your overridden config path for the check if it differs.

Remove the old layer artifacts and session environment on upgrade as described
in [native presentation migration](docs/NATIVE_PRESENTATION.md#upgrade-migration).

For managed Desktop Mode, restore the desktop and stop its separate user guard
before replacing binaries, then reload the user manager after installation:

```sh
pyroshine desktop restore
systemctl --user stop pyroshine-desktop-guard.service
systemctl --user daemon-reload
```

The unit is started on demand. See [Desktop Mode](docs/DESKTOP_MODE.md) for native
compositor requirements and live acceptance checks.

Repeat the build, stop, install, and start steps for subsequent manual upgrades.
Do not replace your config or pairing state with defaults. If validation fails,
stop the service, restore the previous binaries and matching libraries, then
start it again.

## Validation

CI runs these workspace checks:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-features --all-targets -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace --all-features
```

The web interface has its own checks (CI runs them in the `Web interface`
job); the tray is checked with the workspace above:

```sh
cd web
npm ci && npm run typecheck && npm test && npm run build
```

Hardware-dependent tests are `#[ignore]`d, so an ordinary run reports them as
ignored rather than passed. Select them explicitly; a selected check fails if
its opt-in is missing. To verify the pinned PyroWave C API with the library you
just built (the output must show `1 passed` and `pyrowave-ffi: loaded`):

```sh
MOONSHINE_TEST_PYROWAVE=1 \
MOONSHINE_PYROWAVE_LIBRARY=/tmp/pyrowave-install/lib/libpyrowave-shared.so.1 \
  cargo test -p moonshine-core session::stream::video::pyrowave::tests::ffi_loads_pinned_api \
  -- --ignored --exact --nocapture
```

On a host with a GPU render node, the DMA-BUF source-ownership import test:

```sh
MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core \
  session::stream::video::pipeline::dmabuf::tests::gpu_import_after_source_owner_teardown_and_fd_reuse \
  -- --ignored --exact --nocapture
```

The Pixelforge encoder-input slot contract, and the decoded static-scene
recovery check for every conventional codec (needs `ffmpeg`):

```sh
MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core \
  session::stream::video::pipeline::convert::tests::encoder_input_slots_rotate_on_gpu \
  -- --ignored --exact --nocapture
MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core \
  session::stream::video::pipeline::convert::tests::static_recovery_decodes_to_the_latest_frame_on_gpu \
  -- --ignored --exact --nocapture
```

Parsers and protocol handlers for client input (RTSP framing, SDP, control,
input, media PING and PulseAudio clients) have seeded, bounded fuzz tests in
the ordinary suite. A longer campaign scales their iterations, and another
seed gives a different reproducible input sequence:

```sh
MOONSHINE_FUZZ_ITERATIONS=50 MOONSHINE_FUZZ_SEED=7 \
  cargo test -p moonshine-core --lib -- mutated_ arbitrary_bytes_never_panic
```

### Known-defect characterizations

Confirmed findings that are not fixed yet have tests stating the corrected
contract, ignored with a `known defect: review 2026-10-05 <ID>` reason and
listed in [`scripts/known_defects.toml`](scripts/known_defects.toml). CI runs
`python3 scripts/known_defects.py`, which requires each one to fail with its
recorded message. A fix removes the test's `#[ignore]` and its manifest entry
in the same change; the checker reports a known-defect test that passes as an
error. GPU entries run only with `--gpu` and are otherwise
reported as not run.

The ordinary workspace tests also start real private D-Bus processes in
temporary directories to check management socket cleanup and restart, and
the standalone sandbox bus when no user manager is started. The full
namespace and application lifecycle still need the sandbox tests below.

With bubblewrap installed, the application sandbox cases (exit reports, a
crash, ignored SIGTERM and descendants on stop, the working directory of the
application and its hooks):

```sh
MOONSHINE_TEST_SANDBOX=1 cargo test -p moonshine-core \
  session::application::tests::sandbox -- --ignored --test-threads 1 --nocapture
```

With access to `/dev/uhid` (the installed udev rules grant it to the seat
user), the virtual pads' device identities and thread lifetimes:

```sh
MOONSHINE_TEST_DEVICES=1 cargo test -p moonshine-core gamepad::compatibility_tests -- --ignored --test-threads 1 --nocapture
```

`moonshine-pad-test` creates one pad and moves its sticks, buttons and touchpad
so a game or `evtest` can be checked by hand.

Repeated-session acceptance on real hardware uses the benchmark's
[lifecycle cycles](docs/BENCHMARKING.md#lifecycle-cycles).

For codec, compositor, or transport changes, also run the relevant
[GPU validation matrix](docs/PYROWAVE.md), [benchmarks](docs/BENCHMARKING.md),
and [reconnect checks](docs/reconnect-validation.md). Document which hardware
and clients you tested and any checks you could not run.

When changing configuration, update [CONFIGURATION.md](docs/CONFIGURATION.md)
together with the Rust fields, defaults, and examples. Keep supporting guides
in `docs/` and link them from the [documentation index](docs/README.md).

## Publishing a release

Record notable changes under `Unreleased` in the [fork changelog](docs/CHANGELOG.md)
as you make them. Keep entries concise and focused on user-visible behavior;
use `Added`, `Changed`, `Deprecated`, `Removed`, `Fixed`, or `Security` sections.
The [upstream history](docs/UPSTREAM_CHANGELOG.md) is an archive and should not
receive new fork release entries.

The release workflow validates the exact tagged commit and publishes nothing
unless every check passes. The checks run in parallel with the build:
formatting, Clippy, rustdoc, the workspace tests, the pinned PyroWave FFI
check (it must run, not be skipped), `scripts/known_defects.py`, and the web
interface checks. It records the commit,
`Cargo.lock` hash, Git and native pins, toolchain and every suite's result in
`release-validation.json`, published with the release and included in
`SHA256SUMS`. Publishing uses the GitHub `release` environment, and waits for
approval only if that environment has required reviewers. Configure them to hold
releases, and approve only
after the hardware acceptance (GPU tests with `MOONSHINE_TEST_GPU=1`, the controller device tests with
`MOONSHINE_TEST_DEVICES=1`, benchmark lifecycle and
reconnect cycles, and the [reconnect checks](docs/reconnect-validation.md) with
real clients) passed on that commit. A skipped or unexecuted hardware check is
not a pass; list it in the release notes instead.

`dev` carries the version being developed. Raise it in a pull request to `dev` as
soon as the next version is decided: update `[workspace.package].version` in
`Cargo.toml` and run `python3 scripts/changelog.py sync-versions`. The notes stay
under `Unreleased`, and nightlies become prereleases of that version. Edit no
other version: `sync-versions` and `prepare` (below) write it to every copy — the
workspace members in `Cargo.lock` and the web interface's `package.json` and
`package-lock.json` (its build stamps the version the server checks) — and
`check` fails while any copy differs.

When `dev` is ready, prepare the release there, in a pull request like any other,
so that `dev` and `main` keep the same version and changelog. Use Python 3.11 or
newer (no additional packages are needed):

```sh
# Replace the date with the intended release date.
python3 scripts/changelog.py prepare --date YYYY-MM-DD
python3 scripts/changelog.py check
python3 -m unittest discover -s scripts -p 'test_changelog.py'
```

`prepare` moves the `Unreleased` notes into a dated entry for the workspace
version, leaves an empty `Unreleased` section for future changes, and
synchronizes the version copies. It refuses empty notes or an already
documented version. Review the result and commit the changelog and synchronized
version files together with the version bump. To inspect the exact release body:

```sh
python3 scripts/changelog.py notes --tag vX.Y.Z
```

`check` and CI only validate entries and versions; they do not create or commit
them. If a release tag was pushed before preparation, rerunning that tag still
checks the old commit. The release tag must point to a commit containing the
prepared entry.

Merging the preparation into `dev` builds one more nightly, numbered as a
prerelease of the version being released: the release candidate. Verify its
packaged service and PyroWave library, then open the pull request from `dev` to
`main`. Its Changelog check names the release that merging will cut, and GitHub
blocks the merge until it passes. It fails when:

- the version was not raised: it is already released, or lower than the latest
  release;
- the version is a prerelease, or its copies or changelog entry are missing;
- notes merged since the preparation are still under `Unreleased`; move those
  into the release's entry.

**Merging that pull request publishes the release.** The
[stable release workflow](.github/workflows/stable.yaml) tags the merge commit
`vX.Y.Z` from the workspace version and runs the release workflow on it; there is
no tag to push. If the version is already released, it warns and publishes
nothing.

To release by hand instead, for example after a failed tag job, push the tag
yourself. The release workflow refuses a stable tag whose commit is not on
`main`:

```sh
# Example only: replace with the version being released.
git switch main && git pull --ff-only
git tag -a vX.Y.Z -m "Pyroshine vX.Y.Z"
git push origin vX.Y.Z
```

CI checks the changelog against the workspace version. The
[release workflow](.github/workflows/release.yaml) checks the tagged commit
first: the tag must match `Cargo.toml`, and the latest dated changelog
entry must match that version and contain change bullets. Missing entries,
invalid dates, duplicate headings, or placeholder-only notes stop publication.
The matching entry becomes the GitHub release body, keeping published notes
aligned with the repository.

The workflow builds on Ubuntu 24.04 and publishes a GitHub Release containing the
portable x86_64 archive, installer, Debian/RPM/Arch packages, and `SHA256SUMS`.
It can also be run with `workflow_dispatch` for an existing tag; `dry_run` runs
every check and builds the packages without publishing them, for testing a
change to the workflow from its branch. Check that the
workflow succeeded and all assets are attached, then test installation and an
upgrade from the previous release.

Stable releases, nightlies and prereleases all run this workflow. It reuses
compiled dependencies and the PyroWave library from earlier runs, so the first
run after a dependency, Rust or PyroWave change takes longer. To build
everything from source, delete the repository's Actions caches first.

### Nightlies and prereleases

The [nightly workflow](.github/workflows/nightly.yaml) runs on every push to
`dev`. It numbers the build as the next `vX.Y.Z-prerelease.N`, where `X.Y.Z` is
the version on `dev`, or the patch after it while that version is the last
release. It writes that version and the `Unreleased` notes to a
commit only the tag points to, then runs the release workflow on it. Nothing is
committed to `dev`, and there is no prerelease version to edit. When several merges arrive
during a build, the next nightly contains all of them. To build `dev` again,
start the workflow with `workflow_dispatch` on `dev`.

A failed build keeps its tag without a release, and the next nightly takes the
next number. Re-run the failed jobs to publish the same one.

To cut a prerelease by hand, for example from a feature branch, follow the
release steps on that branch with a `-prerelease` or `-prerelease.N` version,
for example `0.18.0-prerelease.1` in `Cargo.toml` and a dated
`## [v0.18.0-prerelease.1]` changelog entry:

```sh
git tag -a v0.18.0-prerelease.1 -m "Pyroshine v0.18.0-prerelease.1"
git push origin v0.18.0-prerelease.1
```

The [prerelease workflow](.github/workflows/prerelease.yaml) runs the release
workflow for these tags, with the same validation, `release` environment
approval and assets, and marks the GitHub release as a prerelease; the
release workflow itself ignores them. It can also be run with
`workflow_dispatch` for an existing prerelease tag. Other suffixed tags such as
`v1.2.3-rc.1` go through the release workflow as before and are not published
to the pacman repository.

Packaging is defined in [nfpm.yaml](nfpm.yaml) (one package: the server with
its tray, the web interface's files and the application-menu entry; it replaces
the former `pyroshine-ui` package) and [dist/](dist/).
Keep the portable and native package integration files consistent when
changing service, udev, policy or desktop-entry paths.

### Pacman repository

The [`[pyrowave]` pacman repository](https://github.com/karsyboy/pyrowave-packages) publishes
`pyroshine-bin`, which repackages the newest stable release's Arch package, and
`pyroshine-prerelease-bin`, which follows the newest release including
prereleases. After a stable release or a prerelease is published, the release
workflow's `pacman` job starts that repository's **Publish** workflow, so a
release needs no further step. The job needs the `PACKAGES_DISPATCH_TOKEN`
secret: a fine-grained token with access to `pyrowave-packages` only and the
**Actions: Read and write** permission. If the job fails, run **Publish** in
`pyrowave-packages` by hand.

When changing the `archlinux` dependencies in the nfpm files, update both
PKGBUILDs there to match.
