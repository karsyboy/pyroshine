# Pyroshine on NixOS

Use this module instead of the prebuilt `.deb`/`.rpm`/portable installer.
It builds against your NixOS dependency set, installs device integration, and starts the server declaratively. GPU/driver and client
[requirements](../README.md#requirements) still apply. The flake defines
`x86_64-linux` and `aarch64-linux` packages; that does not establish that every
ARM system can stream.

Nix retains the upstream names: executable **`moonshine`**, module
**`services.moonshine`**, system service **`moonshine.service`**. There is no
`pyroshine@<user>` unit here. The package includes the web management
interface and its application-menu entry; the module adds the package to
`environment.systemPackages`, which puts `moonshine` on `PATH`. The service shows the desktop tray
itself while its user is signed in to a desktop, as on other distributions.

## Install and configure

1. Add Pyroshine to your system flake's inputs:

   ```nix
   inputs.pyroshine.url = "github:karsyboy/pyroshine/main";
   ```

   Pass your flake inputs to the NixOS configuration as usual (for example with
   `specialArgs = { inherit inputs; };` in your `nixosSystem` definition).
2. Import the module and set the streaming user. Replace `alice`
   with your existing account. This example
   installs native Steam and fixes both default Steam executable paths:

   ```nix
   { inputs, ... }:
   {
     imports = [ inputs.pyroshine.nixosModules.default ];
     programs.steam.enable = true;

     services.moonshine = {
       enable = true;
       user = "alice";
       # Opens streaming ports globally: use only on a trusted LAN/VPN host.
       # For a host with public interfaces, keep false and restrict the firewall yourself.
       openFirewall = true;
       settings = {
         application = [ {
           title = "Steam";
           command = [ "/run/current-system/sw/bin/steam" "-steamos3" "steam://open/bigpicture" ];
         } ];
         application_scanner = [ {
           type = "steam";
           library = "$HOME/.local/share/Steam";
           command = [ "/run/current-system/sw/bin/steam" "-steamos3" "-bigpicture" "steam://rungameid/{game_id}" ];
         } ];
       };
     };
   }
   ```

   `openFirewall` opens TCP 47984, 47989 and 48010, and UDP 5353 (discovery)
   and 47998–48001 (or the ports set in `settings`). It opens the web interface
   (TCP and UDP 47990) only when `settings.management.address` lets other
   computers reach it. See
   [network and firewall](INSTALLATION.md#network-and-firewall).

   This module replaces the nixpkgs `services.moonshine` module (through
   `disabledModules`), so use the options shown here rather than the ones on
   search.nixos.org: for example `openFirewall` instead of `firewallInterfaces`.

   Set up your GPU driver through your NixOS hardware configuration. The module
   enables `hardware.graphics`, but it does not select/configure a proprietary
   NVIDIA driver for you. The built package includes the PyroWave library,
   libva and host driver search paths. Intel GPUs encode H.264/HEVC/AV1
   through VA-API: add Intel's media driver with
   `hardware.graphics.extraPackages = [ pkgs.intel-media-driver ];`.
   The x86-64 build includes NVIDIA's TrueHDR runtime. If you restrict
   unfree software by package name, allow `moonshine` and
   `pyroshine-nvidia-truehdr` in `nixpkgs.config.allowUnfreePredicate`.
   The aarch64 build omits the NVIDIA runtime.
3. Apply the configuration:

   ```sh
   sudo nixos-rebuild switch
   systemctl status moonshine --no-pager
   journalctl -u moonshine -b -n 100 --no-pager
   ```

   There is no separate `systemctl enable` step. Startup runs the healthcheck
   before binding its ports. Look for **Pyroshine is ready and waiting for
   connections.** If startup fails, use the reported error and
   [troubleshooting](TIPS.md#healthcheck-fails). Do not run a standalone healthcheck
   while the service is listening; it will report the service's ports as conflicts.
4. As the configured user, install Steam, sign in and install a game. New
   games reach clients on their own while the service runs.
5. As that user, run `moonshine web setup` and open <http://127.0.0.1:47990/>
   (from another computer, [tunnel the port over SSH](MANAGEMENT.md#sign-in-over-ssh)).
   Enter the code and choose a password.
6. [Pair your client](MANAGEMENT.md#pair-a-client) in the browser, or run
   `moonshine pair` and follow the prompts.
7. Quit Steam on the host's desktop, then select **Steam** in the client.

The built-in Steam command paths use `/usr/bin/steam`, which is unsuitable on
NixOS; set both the application and scanner as above. Omit the scanner or use
`application_scanner = [];` to disable scanning. Other omitted fields follow the
[configuration reference](CONFIGURATION.md#toml-structure-and-defaults).
Custom apps need an executable available to the service, preferably an absolute
Nix path.

## Headless input and sleep

The system service creates its own runtime and local management bus. It does
not require lingering or a graphical login. For headless gamepads, add
`uinput` (so the service can create virtual devices through `/dev/uinput`, which
the module's `hardware.uinput` gives to that group) and `input` (for
`/dev/uhid`, which the DualSense uses, and so games can read the virtual
gamepads) to the user's groups. The service runs in the `pyroshine` group, which the
package's udev and polkit rules use for the stream's gamepads, the sandbox's
uinput proxy and sleep inhibition, and the module enables polkit; the user does
not need to join it. A `moonshine` entry in `extraGroups` from older versions
of this guide is harmless and can be removed.

```nix
users.users.alice.extraGroups = [ "uinput" "input" ];
```

Rebuild, then log out/in; reboot if the already-running user manager retains its
old groups. With an active desktop seat, input-device ACLs normally make both
groups optional. The service grants `video` for GPU access. A monitor and GUI are not
required. See [input troubleshooting](TIPS.md#keyboard-mouse-or-gamepads-do-not-work)
for module/device checks.

To let devices with the permission [turn the PC off](TIPS.md#turn-the-pc-off-from-a-device),
activate the rule that the package ships:

```nix
security.polkit.extraConfig = builtins.readFile
  "${config.services.moonshine.package}/share/pyroshine/51-pyroshine-power.rules";
```

## Settings and upgrades

Change `services.moonshine.settings` and run `sudo nixos-rebuild switch`; changes
to the service or generated configuration restart it and end active streams.
The TOML lives in the read-only Nix store, so the web interface's **Settings**
cannot save it. Mutable pairing state stays in the user's data directory
(`~/.local/share/moonshine` by default), and TLS defaults remain under
`~/.config/moonshine`. The service uses `UMask=0077`.
See [Security administration](SECURITY_ADMINISTRATION.md) for private backups,
identity recovery and revocation.

To upgrade, update the Pyroshine input in your system flake, then rebuild:

```sh
nix flake update pyroshine
sudo nixos-rebuild switch
```

## Package-only builds and development

On x86-64, use the unfree build setting to include the NVIDIA runtime:

```sh
NIXPKGS_ALLOW_UNFREE=1 nix build --impure github:karsyboy/pyroshine/main
./result/bin/moonshine --help
```

Building the package alone does not activate the service, device rules
or firewall; use the module for a complete installation. On aarch64, use
`nix build` without the unfree setting. To develop on x86-64:

```sh
NIXPKGS_ALLOW_UNFREE=1 nix develop --impure
cargo build
```

The package does not contain the developer tools. Run one, such as
[`moonshine-bench`](BENCHMARKING.md), from a checkout:

```sh
cargo run --release -p moonshine-tools --bin moonshine-bench -- --help
```

The dev shell supplies build dependencies, clippy and rustfmt. Rust dependencies
come from `Cargo.lock`; maintainers must also check Git hashes in
[package.nix](../nix/package.nix) and PyroWave pins in
[pyrowave.nix](../nix/pyrowave.nix). See the
[pinned dependency guide](PYROWAVE.md#pinned-dependency).
