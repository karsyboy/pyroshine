# NixOS module for the Pyroshine game streaming server.
#
# Runs moonshine as a *system* service on behalf of a regular user (the
# pyroshine@.service template, with start-pyroshine.sh's env bootstrapping done
# declaratively), NOT as a systemd user unit: nixos-rebuild switch only manages
# the lifecycle of system units — user units merely get a daemon-reload — so as
# a user unit every change (including a new config store path in ExecStart)
# would need a manual `systemctl --user restart moonshine`. As a system unit
# the switch restarts it automatically whenever the unit or config changes.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.moonshine;

  settingsFormat = pkgs.formats.toml { };

  # The store-managed source of truth, passed straight to the unit. That is
  # safe because moonshine only ever *writes* a config when the given path
  # doesn't exist; all mutable state lives elsewhere and stays out of the
  # store: pairing state in ~/.local/share/moonshine/state.toml and the
  # self-signed TLS cert/key at the $HOME paths in the webserver config
  # ($HOME et al. are expanded by moonshine at runtime via shellexpand).
  configFile = settingsFormat.generate "moonshine-config.toml" cfg.settings;

  runtimeDir = "/run/user/${toString cfg.uid}";

in
{
  options.services.moonshine = {
    enable = lib.mkEnableOption "Pyroshine, a game streaming server for Moonlight clients";

    package = lib.mkPackageOption pkgs "moonshine" { };

    user = lib.mkOption {
      type = lib.types.str;
      example = "alice";
      description = ''
        User to run moonshine as. Streamed applications run as this user, in
        a sandbox, so it should be the user whose Steam library / applications
        you want to stream.
        Lingering is enabled for this user automatically.
      '';
    };

    uid = lib.mkOption {
      type = lib.types.nullOr lib.types.int;
      default = config.users.users.${cfg.user}.uid or null;
      defaultText = lib.literalExpression "config.users.users.<user>.uid";
      example = 1000;
      description = ''
        Numeric uid of {option}`services.moonshine.user`, used to locate the
        user's runtime dir (`/run/user/<uid>`) and session D-Bus socket, and
        to order the service after `user@<uid>.service`. Only needs to be set
        explicitly when the user's uid is allocated rather than declared
        (check with `id -u <user>`).
      '';
    };

    settings = lib.mkOption {
      inherit (settingsFormat) type;
      default = { };
      example = lib.literalExpression ''
        {
          name = "Pyroshine";
          application = [
            {
              title = "Steam";
              command = [ "/run/current-system/sw/bin/steam" "-steamos3" "steam://open/bigpicture" ];
            }
          ];
        }
      '';
      description = ''
        Pyroshine configuration, generated into a TOML file in the store and
        passed to the daemon. Settings left out fall back to upstream's
        defaults (note: the default application list points at
        `/usr/bin/steam`, so you will want to at least set `application`).
        See <https://github.com/karsyboy/pyroshine> for the format.
      '';
    };

    logFilter = lib.mkOption {
      type = lib.types.str;
      default = "moonshine=info";
      example = "moonshine=info,moonshine_core::tls=error";
      description = ''
        Value for `MOONSHINE_LOG` (env_logger-style filter). The example
        additionally silences the WARN logged for every dropped TLS probe —
        a Moonlight client idling on its Computers screen polls the HTTPS
        port every 5s, spamming "TLS handshake failed" into the journal.
      '';
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Open the GameStream ports in the firewall: HTTP pairing/discovery,
        HTTPS, and RTSP over TCP; video/control/audio over UDP. Port numbers
        follow {option}`services.moonshine.settings` where set. Pyroshine is
        not designed for public networks — only enable this on a LAN or
        VPN-facing firewall.
      '';
    };
  };

  disabledModules = [ "services/networking/moonshine.nix" ];

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.uid != null;
        message = ''
          services.moonshine.uid could not be derived: users.users.${cfg.user}.uid
          is not declared. Set services.moonshine.uid to `id -u ${cfg.user}`
          (or declare a fixed uid for the user).
        '';
      }
    ];

    # Puts `moonshine` on PATH for the healthcheck and pairing subcommands, and
    # is how the polkit rule below gets picked up.
    environment.systemPackages = [ cfg.package ];
    systemd.packages = [ cfg.package ];

    hardware.graphics.enable = true;

    # Grants the `input` group + active-seat ACLs on /dev/uhid, which Pyroshine
    # uses to create the virtual gamepads, and on /dev/uinput, which its uinput
    # proxy uses for the devices that sandboxed applications create.
    services.udev.packages = [ cfg.package ];

    # Loads uinput and gives /dev/uinput to the `uinput` group. Its rule runs
    # after the package's, so on NixOS that group (not `input`) owns
    # /dev/uinput; the active-seat ACL still applies.
    hardware.uinput.enable = true;

    # Group that the package's udev and polkit rules give the stream's
    # gamepads, the uinput proxy's /dev/cuse and the block-type sleep
    # inhibitor to. The service runs with it (SupplementaryGroups below), so
    # the user does not have to join it: polkit gets the groups of the process
    # from the D-Bus daemon. See docs/TIPS.md. The polkit rule needs no wiring
    # here: nixpkgs builds polkit with --datadir=/run/current-system/sw/share
    # and its module links /share/polkit-1 into the system path, so
    # share/polkit-1/rules.d/50-pyroshine-inhibit-sleep.rules is picked up
    # from environment.systemPackages above. Without polkitd, logind refuses
    # the inhibitor to every process that does not run as root.
    security.polkit.enable = true;
    users.groups.pyroshine = { };
    # Before 0.20 the module used a `moonshine` group, and docs/NIXOS.md told
    # users to add it to their extraGroups. Keep declaring it so those
    # configurations still evaluate; nothing grants it any access now.
    users.groups.moonshine = { };

    # Pyroshine's virtual gamepads (upstream ships this as a modules-load.d
    # drop-in). uinput comes from hardware.uinput above.
    boot.kernelModules = [
      "uhid"
      # The uinput proxy for applications in the sandbox (such as Steam Input).
      "cuse"
    ];

    # Keep the user's systemd instance and its session D-Bus alive from boot,
    # independent of any graphical login — moonshine needs both. This is what
    # upstream's `loginctl enable-linger` install step does.
    users.users.${cfg.user}.linger = true;

    systemd.services.moonshine = {
      description = "Pyroshine game streaming server (Moonlight protocol)";
      wantedBy = [ "multi-user.target" ];
      # The user manager owns the runtime dir and the session bus, and its
      # environment is the base of the applications' environment.
      requires = [ "user@${toString cfg.uid}.service" ];
      after = [ "user@${toString cfg.uid}.service" ];
      # The compositor spawns Xwayland (X11 games, i.e. most of Steam, run
      # under it) from the unit's PATH.
      # bubblewrap: every Game Mode application runs in a sandbox.
      path = [
        pkgs.xwayland
        pkgs.bubblewrap
      ];
      environment = {
        MOONSHINE_LOG = cfg.logFilter;
        # What the user manager would have provided, set by hand as in
        # start-pyroshine.sh: the Wayland socket goes in the
        # runtime dir, and the apps get the session bus.
        XDG_RUNTIME_DIR = runtimeDir;
        DBUS_SESSION_BUS_ADDRESS = "unix:path=${runtimeDir}/bus";
      };
      serviceConfig = {
        UMask = "0077";
        User = cfg.user;
        # /dev/dri render nodes are video-group on NixOS. The `input` group is
        # deliberately NOT granted here: the games in the sandbox inherit the
        # service's groups, and `input` would give them every input device.
        # Headless users who want gamepads must add the user to `uinput` and
        # `input`.
        # `pyroshine` gives the service and its games the stream's gamepads and
        # /dev/cuse (the uinput proxy), and lets it keep the computer awake.
        SupplementaryGroups = [
          "video"
          "pyroshine"
        ];
        Nice = -10;
        IOSchedulingClass = "best-effort";
        IOSchedulingPriority = 0;
        MemoryLow = "512M";
        # CAP_SYS_NICE allows PyroWave to request high global Vulkan queue priority
        # so encoding does not stall behind a full game graphics queue. No
        # CapabilityBoundingSet: bubblewrap needs the full bounding set to map
        # the sandbox's user namespace.
        AmbientCapabilities = [ "CAP_SYS_NICE" ];
        ExecStart = "${lib.getExe cfg.package} ${configFile}";
        Restart = "on-failure";
        RestartSec = 5;
        # Host commands must finish before systemd kills the service cgroup.
        KillMode = "mixed";
        TimeoutStopSec = 270;
        # Each sandbox gets a systemd user manager of its own, which must create
        # its own cgroups. Moonshine runs in the `main` subgroup.
        Delegate = true;
        DelegateSubgroup = "main";
      };
    };

    networking.firewall = lib.mkIf cfg.openFirewall {
      allowedTCPPorts = [
        (cfg.settings.webserver.port_https or 47984)
        (cfg.settings.webserver.port or 47989)
        (cfg.settings.stream.port or 48010)
      ];
      allowedUDPPorts = [
        (cfg.settings.stream.video.port or 47998)
        (cfg.settings.stream.control.port or 47999)
        (cfg.settings.stream.audio.port or 48000)
      ];
    };
  };
}
