# Building from source

Build Pyroshine yourself to work on it, or to run it on a system too old for
the [prebuilt packages](INSTALLATION.md). NixOS users build it with the
[flake](NIXOS.md). Run every command from the repository root, as your normal
user.

## Dependencies

You need Git, a current stable Rust toolchain with Cargo, Node.js 20 or newer
(for the web interface), Python 3.11 or newer (for staging TrueHDR) and these
native packages. On Debian and Ubuntu:

```sh
sudo apt-get install -y --no-install-recommends \
  build-essential clang cmake dbus libclang-dev \
  libdrm-dev libgbm-dev libopus-dev libwayland-dev \
  libpipewire-0.3-dev libspa-0.2-dev \
  libxkbcommon-dev pkg-config python3
```

Other distributions need the matching development packages. With Nix,
the [Nix development shell](NIXOS.md#package-only-builds-and-development)
provides the Rust build environment.

For Foundation and Rubylight AC-3 and E-AC-3, add `libavcodec-dev libavutil-dev`
(FFmpeg 5.1 or later) before building. The server loads the matching major
versions of both shared libraries when checking codec availability. The Nix build includes those
libraries in its runtime search path.

To run your build, the host also needs bubblewrap, `dbus-daemon`, Xwayland,
libX11, libXRes and a working GPU driver with EGL and Vulkan; see
[platform compatibility](INSTALLATION.md#platform-compatibility).

## Build

```sh
./scripts/build-pyrowave.sh /tmp/pyrowave-src /tmp/pyrowave-install
cargo build --locked --release --workspace
python3 scripts/stage-truehdr.py target/release/truehdr
(cd web && npm ci && npm run build)
```

| Output | What it is |
| --- | --- |
| `target/release/moonshine` | The server with its tray; installed as `pyroshine` |
| `/tmp/pyrowave-install/lib/libpyrowave-shared.so.1` | The PyroWave encoder. Without it, the server offers only H.264, HEVC and AV1 |
| `target/release/truehdr/` | The packaged NVIDIA TrueHDR runtime and licenses (Linux x86-64) |
| `web/dist/` | The web interface |
| `target/release/moonshine-bench` | [Benchmark tool](BENCHMARKING.md) for developers |

On Linux x86-64, the staging command downloads NVIDIA's pinned wheel, checks
its SHA-256, and extracts the native libraries and licenses used by TrueHDR.
For an offline build, pass `--wheel` with a local copy of that exact archive.
On other architectures, skip the staging and installation commands for TrueHDR.

Check the build without installing it. Stop any running Pyroshine first,
because the check uses the same ports:

```sh
MOONSHINE_PYROWAVE_LIBRARY=/tmp/pyrowave-install/lib/libpyrowave-shared.so.1 \
  ./target/release/moonshine healthcheck
```

To start it with your web files, also set `MOONSHINE_WEB_ROOT="$PWD/web/dist"`. A file there may be stored as gzip under `name.gz`, as the build does; it is served as `name`.
Streaming needs the device rules and the service from the next section.

## Install your build

This installs to the same places as the native packages, so remove a packaged
or `/opt/pyroshine` installation first. On SteamOS, use the
[install script](INSTALLATION.md#install-script-and-steamos) instead.

1. If you are upgrading, back up `~/.config/moonshine` and
   `~/.local/share/moonshine`, end active streams and stop the service:

   ```sh
   sudo systemctl stop "pyroshine@$USER"
   ```

   If you use [Desktop Mode](DESKTOP_MODE.md), also stop its guard:

   ```sh
   pyroshine desktop restore
   systemctl --user stop pyroshine-desktop-guard.service
   ```

2. Install the files:

   ```sh
   sudo install -Dm755 target/release/moonshine /usr/bin/pyroshine
   sudo install -Dm755 dist/start-pyroshine.sh /usr/bin/start-pyroshine.sh
   sudo install -Dm755 dist/pyroshine-gamescope /usr/bin/pyroshine-gamescope
   sudo ln -sfn pyroshine-gamescope /usr/bin/moonshine-gamescope
   sudo install -Dm755 /tmp/pyrowave-install/lib/libpyrowave-shared.so.1 /usr/lib/libpyrowave-shared.so.1
   sudo install -d /usr/lib/pyroshine
   sudo rm -rf /usr/lib/pyroshine/truehdr
   sudo cp -R target/release/truehdr /usr/lib/pyroshine/truehdr
   sudo install -Dm644 dist/pyroshine@.service /usr/lib/systemd/system/pyroshine@.service
   sudo install -Dm644 dist/pyroshine-desktop-guard.service /usr/lib/systemd/user/pyroshine-desktop-guard.service
   sudo install -Dm644 dist/60-pyroshine.rules /usr/lib/udev/rules.d/60-pyroshine.rules
   sudo install -Dm644 dist/72-pyroshine-isolation.rules /usr/lib/udev/rules.d/72-pyroshine-isolation.rules
   sudo install -Dm644 dist/pyroshine-modules.conf /usr/lib/modules-load.d/pyroshine.conf
   sudo install -Dm644 dist/pyroshine-sysusers.conf /usr/lib/sysusers.d/pyroshine.conf
   sudo install -Dm644 dist/50-pyroshine-inhibit-sleep.rules /usr/share/polkit-1/rules.d/50-pyroshine-inhibit-sleep.rules
   sudo install -Dm644 dist/51-pyroshine-power.rules /usr/share/pyroshine/51-pyroshine-power.rules
   sudo install -Dm644 dist/pyroshine.desktop /usr/share/applications/pyroshine.desktop
   sudo mkdir -p /usr/share/icons /usr/share/pyroshine
   sudo cp -R dist/icons/hicolor /usr/share/icons/
   sudo rm -rf /usr/share/pyroshine/web
   sudo cp -R web/dist /usr/share/pyroshine/web
   sudo install -Dm644 LICENSE /usr/share/licenses/pyroshine/LICENSE
   sudo install -Dm644 moonshine-core/assets/fonts/OFL.txt /usr/share/licenses/pyroshine/NotoSans-OFL.txt
   ```

   The rule in `/usr/share/pyroshine` is not active until you
   [allow devices to turn the PC off](TIPS.md#turn-the-pc-off-from-a-device).

3. Load them:

   ```sh
   sudo ldconfig
   sudo systemd-sysusers
   sudo modprobe -a uinput uhid cuse
   sudo udevadm control --reload
   sudo udevadm trigger
   sudo systemctl daemon-reload
   systemctl --user daemon-reload
   sudo systemctl reload-or-restart polkit.service
   ```

4. On Ubuntu 23.10 and newer, install the AppArmor profile that the application
   sandbox needs:

   ```sh
   sudo install -Dm644 dist/pyroshine.apparmor /etc/apparmor.d/pyroshine
   sudo apparmor_parser -r -W /etc/apparmor.d/pyroshine
   ```

5. Continue with [step 2 of the quick start](../README.md#2-start): check the
   host, then start the service. A host without a desktop login also needs the
   [headless setup](INSTALLATION.md#headless-setup).

To upgrade, build the new revision and repeat these steps. To go back, stop the
service and install the previous build the same way.

If your home directory is not `/home/<user>`, change the
[service's config path](CONFIGURATION.md#file-location-and-loading) before you
start it. If the server does not find PyroWave in `/usr/lib`, set
`MOONSHINE_PYROWAVE_LIBRARY` to the library's path in a service override.
