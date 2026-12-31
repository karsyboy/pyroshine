# Pyroshine documentation

## Set up

- [Quick start](../README.md#quick-start): requirements and Install → Start →
  Set up → Pair → Play.
- [Installation](INSTALLATION.md): packages, the install script (SteamOS,
  Fedora Atomic, portable), platform requirements, headless setup, firewall
  and upgrades.
- [NixOS](NIXOS.md): the `services.moonshine` module.

## Everyday use

- [Web interface and tray](MANAGEMENT.md): sign in (also over SSH), pair
  devices (also from a terminal), play in the browser, applications,
  settings, stream status and history.
- [Desktop Mode](DESKTOP_MODE.md): stream your signed-in KDE Plasma or GNOME
  desktop.
- [Configuration reference](CONFIGURATION.md): every `config.toml` setting
  with its default.
- [Security administration](SECURITY_ADMINISTRATION.md): pairing security,
  web sign-in protections, revocation and identity recovery.
- [Changelog](CHANGELOG.md): releases and upcoming changes.

## Troubleshooting

- [Troubleshooting and recipes](TIPS.md): connection, pairing, health check,
  Steam, input and performance problems, plus optional recipes.
- [Collect a support bundle](TIPS.md#collect-a-support-bundle) for a bug report.
- [GPU compatibility](GPU_COMPATIBILITY.md): what each GPU and driver encodes.

## Development

Start with the [architecture overview](ARCHITECTURE.md): components, data
flow, session lifecycle and the invariants every change keeps. Then open the
guide for the area you change. Each guide ends with its validation steps.

| Area | Guide |
| --- | --- |
| Report a bug or open a pull request | [Contributing](../CONTRIBUTING.md) |
| Build and install from source | [Building from source](BUILDING.md) |
| Nightlies and stable releases | [Releasing](RELEASING.md) |
| Coding-agent rules and upstream policy | [AGENTS.md](../AGENTS.md) |
| Session states, negotiation, authorization, browser clients and teardown | [Session lifecycle](SESSION_LIFECYCLE.md) |
| Mode changes, epochs and reconnect acceptance | [Reconnect validation](reconnect-validation.md) |
| Application discovery, IDs, visibility and box art | [Application catalog](APPLICATION_CATALOG.md) |
| Profiles: a home folder and a Steam of its own per person | [Profiles](PROFILES.md) |
| Launch errors and protocol extensions for clients (Nightjar) | [Client integration](CLIENT_INTEGRATION.md) |
| Management operations, web transport, D-Bus, telemetry, history and the tray | [Management architecture](MANAGEMENT_ARCHITECTURE.md), [web interface](../web/README.md) |
| Capture backends and the frame contract | [Capture backends](CAPTURE_BACKENDS.md) |
| Scene capture, cursor, focus and Steam input | [Compositor](COMPOSITOR.md) |
| Capture admission, encoders, GPU completion and transport | [Capture pipeline](PIPELINE_OPTIMIZATION.md) |
| GPU probing, encoder requirements and device limits | [GPU compatibility](GPU_COMPATIBILITY.md) |
| PyroWave dependency, negotiation, color, FEC and pacing | [PyroWave](PYROWAVE.md) |
| PyroWave record framing and the authenticated bandwidth probe | [PyroWave compatibility](PYROWAVE_COMPATIBILITY.md) |
| Native Wayland/XWayland presentation, HDR and Wine/Proton | [Native presentation](NATIVE_PRESENTATION.md) |
| Native controller identities and report mapping | [Native controllers](NATIVE_CONTROLLERS.md), [DualSense Edge](DUALSENSE_EDGE.md) |
| Existing-desktop takeover and recovery | [Desktop Mode](DESKTOP_MODE.md) |
| Test tiers, CI gates, hardware tests and baselines | [Testing](TESTING.md) |
| Feature status and how each is tested | [Capability inventory](CAPABILITIES.md) |
| Repeatable pipeline measurements | [Benchmarking](BENCHMARKING.md) |
| Runtime stalls, resource bounds and long runs | [Streaming diagnostics](LONG_SESSION_PERFORMANCE.md) |
| Pixelforge and PyroWave patch maintenance | [Vendored dependencies](../vendor/README.md) |
| Upstream Moonshine release history and attribution | [Upstream changelog](UPSTREAM_CHANGELOG.md) |

Guides describe the current design and how to validate it. Dated
investigation reports and measurement logs are not kept here: record new
evidence (revision, hardware, workload and checks not performed) with the
change that needs it. The client is
[Nightjar](https://github.com/RamazanKara/nightjar), maintained separately.
