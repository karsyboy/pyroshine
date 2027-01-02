# Working in Pyroshine

Pyroshine is a Linux game-streaming server derived from Moonshine. It serves
Moonlight-compatible clients and adds native PyroWave streaming. This file
tells coding agents how the repository is laid out, which rules every change
keeps, and which checks to run. It links to the guides that hold the details;
read the ones relevant to your change, not every guide.

Related repositories:

- [Nightjar](https://github.com/RamazanKara/nightjar): the client
  (`karsyboy/nightjar` is the fork, kept level with upstream). Protocol,
  capability-bit and PyroWave wire changes must stay compatible with it; its
  `rubylight-protocol` crate is the reference for the record framing,
  controller identity and link hints Pyroshine serves.
- [`Themaister/pyrowave`](https://github.com/Themaister/pyrowave): the codec,
  vendored in `vendor/pyrowave/` with a numbered patch series. Nightjar pins
  its own decoder build of the same upstream.

## Working approach

- Inspect the relevant code, tests and guide before editing. The current
  implementation is the source of truth; documents can be stale.
- Prefer root-cause fixes over workarounds, and explain the cause.
- Keep changes focused. Avoid unrelated refactors, renames and formatting churn.
- Preserve existing behavior, protocols and defaults unless the task changes
  them. Report an unrelated defect instead of silently redesigning behavior.

## Identity and compatibility

- Packages and portable installs expose the `pyroshine` command and
  `pyroshine@.service`; the Rust server binary is still `moonshine`.
- Crate names, config and state paths (`~/.config/moonshine`,
  `~/.local/share/moonshine`), `MOONSHINE_*` environment variables and
  protocol identifiers keep `moonshine`. Do not rename them: they preserve
  compatibility and ease upstream synchronization.
- Nix keeps the `moonshine` package and executable and the
  `services.moonshine` module; see `docs/NIXOS.md`.
- `dist/` holds the one set of `pyroshine-*` service, udev, polkit and
  AppArmor files, used by `nfpm.yaml`, the release workflow and Nix
  (`nix/package.nix`). The packaged service and the Nix module both run in the
  `pyroshine` group. Upstream's `moonshine-*` copies are not kept.
- Preserve license notices and attribution.
- Code that reads an older form (a former name, a file of an older version)
  is marked `UPGRADE: from <version>, remove in <version>` and kept by the
  rules in `docs/RELEASING.md` ("How long upgrade code is kept"). It never
  goes in a way that gives a client more access.

## Repository map

Rows use paths under `moonshine-core/src/` unless marked as root.
`docs/ARCHITECTURE.md` shows how they fit together. The parts of a large
`foo.rs` live in `foo/`, one concern per file with its tests beside it.

| Area | Responsibility |
| --- | --- |
| Root `src/` | `main.rs` (composition root), `cli.rs`, `daemon.rs` (the server process), `probe.rs` (isolated host probes), `services.rs` (server wiring), `shutdown.rs`, `restart.rs`, `runtime.rs`; subcommands in `commands.rs`, `pair.rs`, `diag.rs` and `web.rs` |
| Root `src/tray/` | Desktop tray (`ksni`, notifications, browser launcher; no GUI toolkit), run by the server as a child process (`launcher.rs`) |
| `config.rs`, `healthcheck.rs`, `healthcheck/`, `gpu.rs`, `egl.rs` | Config stages (`Config`, `ValidatedConfig`, `RuntimeConfig`) and defaults; host checks, encoder probing (`encoders.rs`) and capability bits (`codecs.rs`); capture/encode GPU identity; the one place that creates OpenGL contexts |
| `app_scanner/` | Application catalog: launcher scanners, change watching, stable IDs and visibility (`library.toml`), reconciliation, box art, worker |
| `extensions.rs` | Everything advertised beyond stock Moonlight in `/serverinfo` and DESCRIBE; list a control message only once it is handled |
| `clients.rs`, `clients/`, `state.rs`, `durable.rs`, `tls.rs`, `crypto.rs` | Paired-client trust, permissions and stream settings (`settings.rs`), pairing links (`invitation.rs`), approval by other clients (`approval.rs`) and pairing over SPAKE2 (`pake.rs`), durable `state.toml`, atomic private writes, TLS identity, AES helpers |
| `profiles.rs`, `profiles/` | Profiles, a home folder of its own per person: records, files, `[profiles]` settings (`config.rs`), copies of them (`copy.rs`), their icons (`icons.rs`), their PINs (`pin.rs`), and the PC's Steam games in them (`libraries.rs`, `sync.rs`, `layer.rs`, `steam_files.rs`, and `compat_tools.rs` for the Proton version of each), kept in step by `upkeep.rs` |
| `https.rs`, `true_hdr_runtime.rs`, `true_hdr_runtime/` | The HTTPS client for the server's own requests; NVIDIA's TrueHDR runtime: which one is used, and the pinned copy (`pin.rs`) that the server downloads (`download.rs`), unpacks (`archive.rs`) and checks. Nothing of NVIDIA's goes into the repository or the packages |
| `untrusted.rs` | Reading and changing files that a program in the sandbox may have written, for code outside of it |
| `service_capabilities.rs` | Keeping a capability that the service manager gave the server (NixOS: `CAP_SYS_NICE`) from every program it starts, and giving it to an in-place restart |
| `parent_thread.rs` | The one thread that starts the programs which ask for a signal at their parent's death (bwrap, the private management bus): a runtime thread may end while they run |
| `webserver/`, `power.rs` | GameStream HTTP/HTTPS API, what each client is offered (`client_list.rs`), Rubylight's native API (`native_api.rs`), sleep and shutdown through logind (`power.rs` in both), approval of new clients (`device_approval.rs`), operator pairing, PyroWave bandwidth probe, network test (`path_test.rs`) |
| `rtsp.rs`, `rtsp/`, `ingress.rs`, `discovery.rs` | RTSP server and negotiation (`announce.rs`); bounded connection supervision; mDNS |
| `session/manager.rs`, `session/manager/`, `session/system.rs`, `session/lifecycle.rs` | Session states, transitions, teardown ownership; the production backend that creates resources; worker guards and start latches |
| `session/ids.rs`, `session/error.rs`, `session/failure.rs` | Distinct epoch, authorization and transition ids; typed session, stream and stream-setup errors; operator-facing failures |
| `session/x11_display.rs`, `session/runtime_folder.rs` | What keeps a session's sockets its own: the X display name that it holds, and its runtime folder |
| `session/authorization.rs`, `session/keys.rs`, `session/negotiation.rs` | Authorization generations; keys and nonce ownership; shared numeric domains |
| `session/profile_choice.rs`, `session/profile_choice/` | The selection of a profile in the stream, before the application starts: its window (a Wayland client of the session's compositor), picture, text, icons and input; the start after it is in `session/manager/choosing.rs`, and what may start in `webserver/choosing.rs` |
| `session/browser.rs` | The web interface's Play page as a session client |
| `session/application.rs`, `session/application/`, `session/inhibit.rs` | Application launch in its sandbox, its configuration, environment and exit reports; sleep inhibition |
| `sandbox/` | Upstream Moonshine's bubblewrap sandbox: launch, mounts and registry (`launcher.rs`, `launcher/`), init, session pads, uinput proxy and its Game Mode keyboard/mouse relay (`uinput_seat.rs`), per-sandbox user manager, pausing (`freezer.rs`), host pre/post commands, profiles, how much of the disk an application sees (`view.rs`), layered folders (`layers.rs`) |
| `session/capture/` | Capture backend seam, start/readiness contract, frame contract (`frame.rs`) and capture admission (`admission.rs`) |
| `session/compositor/` | Game Mode capture backend: headless Smithay compositor, the capture steps (`state/`: scene, pacing, direct and composited export), protocol handlers (`handlers/`), focus, cursor, clipboard, Steam classification, input injection, XWayland, color management |
| `desktop/` | Desktop Mode: the separately supervised output/audio guard (`guard.rs`, `guard/`), KDE/GNOME adapters (`native/`), lifecycle RPC, recovery and reconnect grace |
| `session/stream/audio/` | Embedded PulseAudio-compatible server, Opus, audio FEC/encryption, UDP, client microphone |
| `session/stream/control/` | ENet control protocol, peer authorization, clipboard sync, PC commands, input routing (`input/`), connected controllers (`input/gamepads.rs`), uhid virtual pads (`input/virtual_pad/`), feedback, clients that change their address (`roaming.rs`) |
| `session/stream/video/` | Formats, negotiated context, stream handle, diagnostics; PyroWave C API (`pyrowave.rs`, `pyrowave/`) and negotiation (`pyrowave_protocol.rs`); the packets of a client's network test (`path_test.rs`) |
| `session/stream/video/adaptation.rs`, `adaptation/` | Bitrate that follows the network: arrival reports, delay estimate, controller and its simulated network |
| `session/stream/video/transport/` | Packetization, FEC, GSO, pacing, packet sizes, link budget and the packet sender |
| `session/stream/video/pipeline/` | Encoder epochs (`conventional.rs`, `pyrowave.rs`) and their packet consumers, frame credits, loss recovery, DMA-BUF import, compute conversion, conventional encoders behind `backend.rs` (Pixelforge/Vulkan Video, `vaapi/`, `nvenc/` with generated `sys.rs` bindings), HDR metadata, padding removal, failure classification |
| `session/status.rs`, `session/pause.rs`, `session/live_mode.rs`, `session/display_luminance.rs`, `session/doctor.rs`, `session/network_test.rs` | Public session phase; the application's pause; a client's request for another size or rate; how bright its HDR display is; which stage made frames late; when a client may test its network |
| `management/` | Operations (`ops.rs`), event hub, web interface (`web/`, including WebTransport streams and `auth.rs`), D-Bus adapter, config store, editor schema, telemetry, history, update checks, the TrueHDR download (`true_hdr.rs`) |
| `gpu_sensors/`, `hardware_metrics.rs`, `support/` | GPU readings for telemetry; CPU and GPU load for a client's overlay; redacted support bundles |

Other areas:

- `moonshine-management/`: the management contract (D-Bus names, JSON
  documents, errors, proxies). `moonshine-core` and `moonshine-management`
  must never depend on the web interface or the tray.
- `moonshine-tools/`: `moonshine-bench` (`src/bin/bench/`),
  `moonshine-library`, `moonshine-desktop-probe`,
  `moonshine-pad-test` and `moonshine-sandbox-test`.
- `web/`: the React/Material UI web interface (npm only), served as static files.
- `scripts/`: PyroWave build, shader and encoder-binding regeneration,
  changelog tooling, vendor maintenance, measurement harnesses, baselines and
  the hardware-test registry.
- `dist/`, `nfpm.yaml`, `.github/workflows/`: packaging, installer, systemd,
  device permissions and releases. The Arch `pyroshine-bin` PKGBUILD lives in
  `karsyboy/pyrowave-packages`.
- `nix/`, `flake.nix`: Nix package, development shell and service module.
- `vendor/pixelforge/`, `vendor/pyrowave/`, `vendor/tokio-enet/`: generated trees with numbered
  patch series (`vendor/README.md`).

## Where to look

| Change | Guide |
| --- | --- |
| Components, data flow, invariants | `docs/ARCHITECTURE.md` |
| Session states, negotiation, authorization, teardown | `docs/SESSION_LIFECYCLE.md`; reconnects: `docs/reconnect-validation.md` |
| Application discovery and IDs | `docs/APPLICATION_CATALOG.md` |
| Profiles, their files and which one an application runs in | `docs/PROFILES.md` |
| Web interface, management API, tray | `docs/MANAGEMENT_ARCHITECTURE.md`, `docs/MANAGEMENT.md`, `web/README.md`; security: `docs/SECURITY_ADMINISTRATION.md` |
| Client-facing protocol extensions | `docs/CLIENT_INTEGRATION.md` |
| Configuration fields and defaults | `docs/CONFIGURATION.md` and the owning Rust config types |
| Capture backends and the frame contract | `docs/CAPTURE_BACKENDS.md` |
| Capture, cursor, focus, Steam surfaces and input | `docs/COMPOSITOR.md` |
| Admission, encoders, completion and transport | `docs/PIPELINE_OPTIMIZATION.md` |
| GPU and driver support, capability probing | `docs/GPU_COMPATIBILITY.md`, `gpu.rs`, `healthcheck/encoders.rs` (`check_codecs`) |
| PyroWave, FEC, pacing, bandwidth probe | `docs/PYROWAVE.md`, `docs/PYROWAVE_COMPATIBILITY.md` |
| HDR, color management, Wine/Proton | `docs/NATIVE_PRESENTATION.md` |
| Desktop Mode | `docs/DESKTOP_MODE.md` |
| Native controllers | `docs/NATIVE_CONTROLLERS.md`, `docs/DUALSENSE_EDGE.md` |
| Pairing, trust state, TLS identity | `docs/SECURITY_ADMINISTRATION.md` |
| Tests, hardware tests, baselines | `docs/TESTING.md`, `docs/CAPABILITIES.md`, `docs/BENCHMARKING.md`, `docs/LONG_SESSION_PERFORMANCE.md` |
| Build, packaging, releases | `docs/BUILDING.md`, `docs/INSTALLATION.md`, `docs/NIXOS.md`, `docs/RELEASING.md` |
| Release notes | `docs/CHANGELOG.md`; `docs/UPSTREAM_CHANGELOG.md` is an archive |

## Architectural rules

- Desktop Mode display and audio control belong to the separately supervised
  user guard in `desktop/`. Frames travel through PipeWire and capture
  admission; never route media through its administrative RPC. A desktop
  teardown must release all streaming resources before returning to Idle;
  incomplete desktop restoration retains its journal and blocks Desktop Mode,
  not isolated Game Mode.
- Keep session orchestration, compositor scene decisions, encoding, packet
  transport, input and packaging in their owning layers. Extend existing
  interfaces instead of coupling layers or adding parallel systems.
- Use the owning subsystem's error type (`SessionError`, `StreamError`,
  `StreamSetupError`, `ConfigError`, ...) instead of `Result<_, ()>` or a
  string for a failure a caller acts on or reports. Decide by its data, never
  by its message, and log it once, where it is handled. Do not pass a session epoch or an authorization generation as a
  plain integer.
- Capture, rendering, encoding, packetization, UDP/FEC/pacing, Wayland
  presentation and input routing are latency-sensitive. Do not add needless
  allocations, copies, blocking I/O, locks, synchronous waits, per-frame
  logging or indirection there. Keep bounded queues, backpressure and buffer
  release semantics. Existing GPU completion waits are ownership
  requirements; do not remove them without proof.
- Session, audio, video, HDR, resolution, codec and reconnect changes must
  cover initial connection, disconnect, reconnect with changed and unchanged
  settings, epochs, cleanup and stale keys, frames or resources. Use the
  reconnect validation matrix.
- Capture visibility and input focus are separate but interacting. Review
  cursor, scene, Steam overlays and input routing together
  (`docs/COMPOSITOR.md`).
- Applications present on their own Wayland/XWayland surfaces. Never add
  Vulkan interception or replacement surfaces. Native color descriptions are
  the only HDR declarations; buffer depth or format never implies HDR.
- At native boundaries (Vulkan, DMA-BUF handles, uhid, PyroWave), keep
  `unsafe` scopes narrow and explain ownership, lifetime, synchronization, ABI
  and cleanup assumptions, including failure paths.

## Dependencies and configuration

- Root `Cargo.toml` patches only `pixelforge` to `vendor/pixelforge`;
  `moonshine-core`'s Pixelforge dependency stays on its pinned Git source. Do
  not reorganize this.
- Vendor trees are generated: never edit them by hand. Change a numbered patch
  in `vendor/pixelforge-patches/`, `vendor/tokio-enet-patches/` or `vendor/pyrowave-patches/` (Granite
  changes are patches inside the PyroWave series) and run the matching
  `scripts/vendor-*.sh`. PyroWave's compiled shader headers are not in the patches;
  regenerate them as `vendor/README.md` describes. `--check` verifies the reconstruction and pins;
  `--test` runs the dependency's tests. Follow each `LOCAL_CHANGES.md` and
  `vendor/README.md`, and keep Nix in step.
- The core crate uses the patched tokio-enet path dependency. Verify it with
  `scripts/vendor-tokio-enet.sh --check` and `--test` using the pinned crate
  archive in the Cargo cache. See `vendor/tokio-enet/LOCAL_CHANGES.md`.
- For PyroWave pins, C API or build changes, follow the pinned dependency
  process in `docs/PYROWAVE.md`. Keep Rust provenance checks, `nix/pyrowave.nix`
  and the documented pins in sync; never substitute another PyroWave source or
  ABI; check that Nightjar's pinned decoder accepts the bitstream.
- A configuration change (field added, removed or renamed, or a default or
  behavior changed) updates, in the same change: the Rust types and defaults,
  examples, `docs/CONFIGURATION.md`, the editor schema in
  `management/schema.rs` and its section in `management/schema/settings.rs`
  (the schema tests fail otherwise), the UI fixture
  (`MOONSHINE_UPDATE_UI_FIXTURES=1 cargo test -p moonshine-core ui_schema_fixture_is_current`)
  and any affected health check. Undocumented options must be intentionally
  internal.

## Checks

Run from the repository root; iterate with the narrowest test. Native build
prerequisites are in `docs/BUILDING.md`. CI (`.github/workflows/ci.yaml`) runs:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-features --all-targets -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace --all-features
cargo machete
python3 scripts/changelog.py check
python3 -m unittest discover -s scripts -p 'test_changelog.py'
python3 -m unittest discover -s scripts -p 'test_nightly_releases.py'
python3 -m unittest discover -s scripts -p 'test_bench_results.py'
python3 -m unittest discover -s scripts -p 'test_vendor_dependency.py'
scripts/vendor-pixelforge.sh --check
scripts/vendor-pyrowave.sh --check
scripts/vendor-pixelforge.sh --test
python3 scripts/hardware_tests.py check-registry
```

CI also builds PyroWave and runs the ignored
`session::stream::video::pyrowave::tests::ffi_loads_pinned_api` test against
it; `docs/TESTING.md` has the invocation. Web interface changes also run
`npm ci && npm run typecheck && npm test && npm run build` in `web/`.
Management tests need `dbus-daemon`.

- Every `#[ignore]`d test must be listed in `scripts/hardware_tests.toml` with
  its requirements; add the entry with the test.
- Never weaken a test to make it pass.
- Keep `management/web/tests.rs` (authentication, CSRF, Host and origin
  checks, limits) passing; never weaken a web protection to make a client work.
- Fix reproducible bugs with a regression test when that is practical. Test
  behavior and stable contracts, not incidental implementation details.
- Hardware tests are ignored by default, so a run without hardware reports
  them as not run, never as passed. On GPU hosts use
  `python3 scripts/hardware_tests.py run --json <file>` and
  `scripts/record_baseline.py` (`docs/TESTING.md`).
- GPU capture, PyroWave/Vulkan/HDR, compositor, Steam, controllers,
  reconnects and transport need the relevant GPU, client, benchmark or
  acceptance checks as well. Report the hardware and clients tested and the
  checks not performed; a build or unit test is not hardware validation.
- Documentation-only changes need Markdown, relative-link, anchor and path
  checks and `git diff --check`, not a native build.

## Branches

`dev` collects merged work for testing and builds a nightly prerelease from every
merge; `main` holds tested work, and merging `dev` into it publishes the stable
release.
[RELEASING.md](docs/RELEASING.md) has the full path.

- Branch from `dev` and target pull requests at `dev`, never at `main`. Only the
  `dev` to `main` release pull request targets `main`, and it is merged with a
  merge commit.
- Upstream synchronization and dependency updates also go to `dev` first.
- A merge into `main` is a public release: never do it without the owner's
  explicit approval. Do not commit or push directly to `main`, and do not edit versions for a
  nightly; its workflow numbers it.

## Changes and documentation

- Remove obsolete paths when a replacement is complete; add compatibility
  shims only for a real compatibility need. Update tests and docs with the
  code.
- Record user-visible changes under `Unreleased` in `docs/CHANGELOG.md`, using
  the categories in `CONTRIBUTING.md`. Never add fork entries to
  `docs/UPSTREAM_CHANGELOG.md`.
- Comments explain intent, protocol quirks, safety invariants and
  non-obvious performance decisions; do not narrate code.

Documentation has two audiences:

- **User guides** (`README.md`, `INSTALLATION.md`, `BUILDING.md`, `MANAGEMENT.md`,
  `CONFIGURATION.md`, `TIPS.md`, `SECURITY_ADMINISTRATION.md`, `NIXOS.md`):
  task-oriented, plain language, numbered steps with the command next to each
  step, who runs it and what success looks like.
- **Technical guides** (`ARCHITECTURE.md` and the subsystem guides): the
  current design, contracts and invariants, with a final validation section
  for automated and hardware checks. Describe the design, not its history;
  keep rationale only where it prevents a wrong simplification. Do not commit
  dated investigation reports to `docs/`.

Use one `#` title, descriptive `##` headings, short paragraphs, tables for
reference data, `sh`/`toml`-tagged code blocks and relative links. Give each
topic one authoritative place and link to it. Link new guides from
`docs/README.md`. Update this file when boundaries, canonical commands,
document locations or repository-wide rules change.

## Upstream synchronization

Approved upstream changes go through `dev` like any other change, on their own
branch, and reach `main` only with a tested release.

Upstream is [Moonshine](https://github.com/hgaiser/moonshine), configured as
the `upstream` remote (branch `main`); `origin` is the fork. Verify with
`git remote -v` rather than assuming. Fork history begins after upstream
v0.16.1 (see `docs/UPSTREAM_CHANGELOG.md`). Pinned third-party sources have
their own upstreams: PyroWave (`Themaister/pyrowave`, vendored with local
patches; see `vendor/pyrowave/LOCAL_CHANGES.md`), Pixelforge
(`hgaiser/pixelforge`, vendored with local patches; see
`vendor/pixelforge/LOCAL_CHANGES.md`), the Git-pinned Smithay revision in
`Cargo.toml`, and `pixelforge-ash`, the ash release Pixelforge depends on.

Staying reasonably compatible with upstream is an ongoing goal. Bug fixes,
security fixes, performance, compatibility and maintenance improvements, useful
features and architectural improvements are worth bringing in when they fit the
fork and do not break, remove or undermine fork-specific functionality.

Synchronization is never automatic:

1. Identify the upstream repository and branch from the remote configuration
   and these documents.
2. Determine how the fork differs from upstream in the affected areas
   (`git merge-base`, `git log`, `git diff`).
3. Review the upstream changes being considered.
4. Evaluate conflicts and regression risks.
5. Decide whether the changes provide meaningful value to the fork.
6. Identify fork-specific adaptations required.

**Explicit approval is required before applying anything.** Agents may fetch,
inspect and compare upstream and prepare a recommendation summarizing the
relevant changes, why they are useful, affected areas, expected conflicts,
fork behavior at risk and proposed validation. No agent may merge, cherry-pick,
rebase onto, copy, port or otherwise apply upstream changes into this fork
without explicit approval from the repository owner, even when the change is
small, documentation-only, conflict-free or obviously beneficial.

**Upstream repositories are read-only.** Never push to, commit to, open or
update pull requests against, modify branches or settings of, merge into, or
create releases in any upstream repository. All work stays in this fork unless
the owner explicitly instructs otherwise.

**Fork functionality takes priority.** Do not remove or weaken fork-specific
behavior (PyroWave streaming, the authorization/teardown model, late
composition, DualSense Edge support, packaging identity and others documented
here) merely to reduce divergence. When upstream and fork requirements conflict,
understand why the fork differs, preserve intentional behavior, adapt the
upstream change cleanly where possible, and report unavoidable divergence.
