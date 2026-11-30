{
  lib,
  rustPlatform,
  addDriverRunpath,
  cmake,
  pkg-config,
  libdrm,
  libevdev,
  libpulseaudio,
  pipewire,
  libxkbcommon,
  libgbm,
  libopus,
  vulkan-loader,
  wayland,
  libglvnd,
  libva,
  callPackage,
  pyrowave ? callPackage ./pyrowave.nix { },
  pyroshine-web ? callPackage ./web.nix { },
}:

let
  version = (lib.importTOML ../Cargo.toml).workspace.package.version;

  # Only what the build actually consumes, so touching flake.nix, the README,
  # or CI config doesn't rebuild the world. The web interface is its own
  # derivation (web.nix).
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
      ../moonshine-core
      ../moonshine-management
      ../moonshine-tools
      ../dist
      ../vendor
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

  # The local inputtino-sys patch includes its native C++ source tree.
  postPatch = ''
    substituteInPlace vendor/inputtino/bindings/rust/inputtino-sys/build.rs \
      --replace-fail 'println!("cargo:rustc-link-lib=c++");' ""
  '';

  cargoBuildFlags = [ "--workspace" ];

  nativeBuildInputs = [
    addDriverRunpath # see postFixup
    cmake # inputtino-sys and aws-lc-sys build their C/C++ via cmake
    pkg-config
    rustPlatform.bindgenHook # inputtino-sys generates its bindings at build time
  ];
  # cmake above is only for vendored crates' build scripts; the workspace
  # itself is plain cargo, so don't let cmake's setup hook take over
  # configurePhase.
  dontUseCmakeConfigure = true;

  buildInputs = [
    libdrm
    libevdev
    libpulseaudio
    pipewire
    libxkbcommon
    libgbm # smithay's GPU buffer allocation (split out of mesa in nixpkgs)
    libopus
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
  '';

  postFixup = ''
    # NVIDIA (and GPU generally): pixelforge opens libvulkan.so.1 with
    # dlopen (ash's "loaded" feature) and smithay's GL renderer does the
    # same for libEGL, so neither lands in DT_NEEDED and the automatic
    # buildInputs RUNPATH doesn't cover them. The VA-API encoder opens
    # libva.so.2 the same way. Add the Vulkan loader, glvnd dispatch and
    # libva explicitly, and /run/opengl-driver/lib (addDriverRunpath) so the
    # NVIDIA userspace driver (its Vulkan ICD, libcuda, libnvidia-encode)
    # resolves at runtime; libva finds VA drivers (hardware.graphics.
    # extraPackages, e.g. intel-media-driver) under /run/opengl-driver.
    patchelf --add-rpath ${
      lib.makeLibraryPath [
        vulkan-loader
        libglvnd
        libva
        pyrowave
      ]
    } $out/bin/moonshine
    addDriverRunpath $out/bin/moonshine
  '';

  meta = {
    description = "Pyroshine server with native PyroWave support";
    homepage = "https://github.com/karsyboy/pyroshine";
    license = lib.licenses.bsd2;
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
    ];
    mainProgram = "moonshine";
  };
}
