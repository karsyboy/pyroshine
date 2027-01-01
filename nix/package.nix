{
  lib,
  rustPlatform,
  stdenv,
  addDriverRunpath,
  cmake,
  pkg-config,
  libdrm,
  pipewire,
  libxkbcommon,
  libgbm,
  libopus,
  ffmpeg,
  vulkan-loader,
  wayland,
  libglvnd,
  libva,
  libx11,
  libxres,
  callPackage,
  pyrowave ? callPackage ./pyrowave.nix { },
  pyroshine-web ? callPackage ./web.nix { },
  truehdr ? callPackage ./truehdr.nix { },
}:

let
  version = (lib.importTOML ../Cargo.toml).workspace.package.version;

  withTrueHdr = stdenv.hostPlatform.isLinux && stdenv.hostPlatform.isx86_64;

  # Only what the build actually consumes, so touching flake.nix, the README,
  # or CI config doesn't rebuild the world. The web interface and PyroWave are
  # derivations of their own (web.nix, pyrowave.nix). Cargo reads the manifest
  # of every workspace member, so moonshine-tools is here without being built.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../LICENSE
      ../src
      ../moonshine-core
      ../moonshine-management
      ../moonshine-tools
      ../dist
      ../vendor/pixelforge
      ../vendor/tokio-enet
    ];
  };
in
rustPlatform.buildRustPackage {
  pname = "moonshine";
  inherit version src;

  # No vendor hash to maintain: crates.io checksums come straight from
  # Cargo.lock, and git dependencies are fetched at eval time by the rev the
  # lockfile pins (allowBuiltinFetchGit), so the lockfile the maintainers
  # already keep up to date is the single source of truth.
  cargoLock = {
    lockFile = ../Cargo.lock;
    allowBuiltinFetchGit = true;
  };

  # Only the server, as in the other packages; moonshine-tools is for developers.
  cargoBuildFlags = [
    "-p"
    "moonshine"
  ];

  nativeBuildInputs = [
    addDriverRunpath # see postFixup
    cmake # aws-lc-sys builds its C via cmake
    pkg-config
    rustPlatform.bindgenHook # pipewire-sys and libspa-sys generate their bindings at build time
  ];
  # cmake above is only for vendored crates' build scripts; the workspace
  # itself is plain cargo, so don't let cmake's setup hook take over
  # configurePhase.
  dontUseCmakeConfigure = true;

  buildInputs = [
    libdrm
    pipewire
    libxkbcommon
    libgbm # smithay's GPU buffer allocation (split out of mesa in nixpkgs)
    libopus
    ffmpeg
    vulkan-loader
    wayland
    pyrowave
  ];

  # The tests exercise the compositor/encoder paths and expect devices
  # (GPU, uinput) that the build sandbox does not have.
  doCheck = false;

  postInstall = ''
    install -Dm644 dist/pyroshine-desktop-guard.service $out/lib/systemd/user/pyroshine-desktop-guard.service
    substituteInPlace $out/lib/systemd/user/pyroshine-desktop-guard.service \
      --replace-fail /usr/bin/pyroshine $out/bin/moonshine

    # The web management interface, found next to the executable
    # (bin/../share/pyroshine/web). The server shows the desktop tray itself
    # (a child process of bin/moonshine) in desktop sessions.
    mkdir -p $out/share/pyroshine
    cp -r ${pyroshine-web} $out/share/pyroshine/web
    install -Dm644 dist/pyroshine.desktop $out/share/applications/pyroshine.desktop
    substituteInPlace $out/share/applications/pyroshine.desktop \
      --replace-fail 'Exec=pyroshine ' "Exec=$out/bin/moonshine "
    mkdir -p $out/share/icons
    cp -r dist/icons/hicolor $out/share/icons/hicolor

    # The licenses of the server and of the font that is built into it.
    install -Dm644 LICENSE $out/share/licenses/pyroshine/LICENSE
    install -Dm644 moonshine-core/assets/fonts/OFL.txt $out/share/licenses/pyroshine/NotoSans-OFL.txt

    # Runs a game in gamescope at the client's resolution (see
    # docs/TIPS.md), also under upstream's name. gamescope itself comes from
    # the user's PATH.
    install -Dm755 dist/pyroshine-gamescope $out/bin/pyroshine-gamescope
    ln -s pyroshine-gamescope $out/bin/moonshine-gamescope

    # Input-group access + active-seat ACLs for /dev/uinput and /dev/uhid,
    # and /dev/cuse for the sandbox's uinput proxy; picked up by
    # services.udev.packages. The same files as the native packages.
    install -Dm644 dist/60-pyroshine.rules $out/lib/udev/rules.d/60-pyroshine.rules
    # Gives the sandbox's pads to the pyroshine group, not the seat's user.
    install -Dm644 dist/72-pyroshine-isolation.rules $out/lib/udev/rules.d/72-pyroshine-isolation.rules

    # Polkit rule that lets the 'pyroshine' group hold a block-type sleep
    # inhibitor. The group itself is declared in the NixOS module.
    install -Dm644 dist/50-pyroshine-inhibit-sleep.rules \
      $out/share/polkit-1/rules.d/50-pyroshine-inhibit-sleep.rules

    # Not active; see docs/NIXOS.md.
    install -Dm644 dist/51-pyroshine-power.rules $out/share/pyroshine/51-pyroshine-power.rules
  '' + lib.optionalString withTrueHdr ''
    mkdir -p $out/lib/pyroshine
    ln -s ${truehdr} $out/lib/pyroshine/truehdr
  '';

  postFixup = ''
    # NVIDIA (and GPU generally): pixelforge opens libvulkan.so.1 with
    # dlopen (ash's "loaded" feature) and smithay's GL renderer does the
    # same for libEGL, so neither lands in DT_NEEDED and the automatic
    # buildInputs RUNPATH doesn't cover them. The VA-API encoder opens
    # libva.so.2 the same way, and the focus of X11 windows libX11 and
    # libXRes. Add the Vulkan loader, glvnd dispatch, libva and the X11
    # libraries explicitly, plus FFmpeg for the optional audio codecs.
    # Add /run/opengl-driver/lib (addDriverRunpath) so the
    # NVIDIA userspace driver (its Vulkan ICD, libcuda, libnvidia-encode)
    # resolves at runtime; libva finds VA drivers (hardware.graphics.
    # extraPackages, e.g. intel-media-driver) under /run/opengl-driver.
    patchelf --add-rpath ${
      lib.makeLibraryPath [
        vulkan-loader
        libglvnd
        libva
        libx11
        libxres
        ffmpeg.lib
        pyrowave
      ]
    } $out/bin/moonshine
    addDriverRunpath $out/bin/moonshine
  '';

  meta = {
    description = "Pyroshine server with native PyroWave support";
    homepage = "https://github.com/karsyboy/pyroshine";
    license = [ lib.licenses.bsd2 ] ++ lib.optional withTrueHdr lib.licenses.unfree;
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
    ];
    mainProgram = "moonshine";
  };
}
