# Testing and regression baselines

Pyroshine's checks fall into three tiers. Hardware-independent tests run in
every CI build. Hardware tests and performance baselines need a real GPU (and
sometimes a user systemd session, input devices or a Pulse client) and are run
on test hosts with the commands below. A tier that did not run is reported as
not run, never as passed.

| Tier | Runs where | Pass/fail? | Entry point |
| --- | --- | --- | --- |
| Unit and integration tests | CI and any host | yes | `cargo test --workspace --all-features` |
| Hardware tests (`#[ignore]`d) | GPU test hosts | yes | `scripts/hardware_tests.py run` |
| Lifecycle cycles on the real backend | GPU test hosts | yes | `moonshine-bench --cycles` / `--reconnect-cycles` |
| Performance baselines | GPU test hosts | no (measurements) | `scripts/record_baseline.py`, `scripts/bench_results.py` |

Performance results are measurements, not pass/fail tests: a comparison only
fails on limits you pass explicitly (see [benchmarking](BENCHMARKING.md#comparing-runs)).

## Hardware-independent tests and CI gates

CI (`.github/workflows/ci.yaml`) runs on every pull request to `dev` or `main`:

| Gate | Command |
| --- | --- |
| Formatting | `cargo fmt --all -- --check` |
| Lint | `cargo clippy --workspace --all-features --all-targets -- -D warnings` |
| Unit/integration tests | `cargo test --workspace --all-features` |
| Hardware-test registry and availability report | `python3 scripts/hardware_tests.py check-registry` and `report` |
| Benchmark and hardware tooling | `python3 -m unittest discover -s scripts -p 'test_bench_results.py'` |
| Documentation | `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace --all-features` |
| Unused dependencies | `cargo machete` |
| Pinned PyroWave ABI | the `ffi_loads_pinned_api` test, [below](#hardware-tests) |
| Changelog and release tooling | `python3 scripts/changelog.py check`, and `python3 -m unittest discover -s scripts -p '<file>'` for `test_changelog.py` and `test_nightly_releases.py` |
| Vendored sources | `scripts/vendor-pixelforge.sh --check`/`--test`, `scripts/vendor-pyrowave.sh --check`, `scripts/vendor-tokio-enet.sh --check`/`--test`, and `python3 -m unittest discover -s scripts -p 'test_vendor_dependency.py'` |
| Web interface | in `web/`: `npm ci && npm run typecheck && npm test && npm run build` |

The session state machine is covered by deterministic tests against a fake
backend in `moonshine-core/src/session/manager/lifecycle_tests.rs`: every
transition held, cancelled or failed; 100 full and 100 reconnect cycles across
every negotiated axis; stale generations and completed sessions unable to
affect newer ones; every application sandbox stopped exactly once; bounded
teardown. Control-stream peer replacement, silent and clean client loss and
retained controllers are in `session/stream/control/`; media epochs, endpoint
discovery and pause/stop interruption in `session/stream/video/tests.rs` and
`session/stream/audio/mod.rs` and `audio/pulse_server/tests/`; what an encoder answers to reported losses in
`session/stream/video/pipeline/recovery.rs`.

The parsers and protocol handlers for client input have seeded, bounded fuzz
tests in the ordinary suite. For a longer campaign, scale their iterations and
pick another reproducible seed:

```sh
MOONSHINE_FUZZ_ITERATIONS=50 MOONSHINE_FUZZ_SEED=7 \
  cargo test -p moonshine-core --lib -- mutated_ arbitrary_bytes_never_panic
```

Managed Desktop Mode has a separate [physical KDE/GNOME acceptance matrix](DESKTOP_MODE.md#validation).
Its injected-platform recovery tests do not establish compositor or audio compatibility.

## Hardware tests

Every ignored test is listed in `scripts/hardware_tests.toml` with what it
needs; CI fails when a new ignored test is not registered. Each test asserts
its own enabling variable, so a test run without it fails instead of passing.

```sh
# What this host can run, without running anything:
python3 scripts/hardware_tests.py report
# Run everything available, logs and a JSON report in one directory:
python3 scripts/hardware_tests.py run --json ~/hw/report.json \
  --pyrowave-library /tmp/pyrowave-install/lib/libpyrowave-shared.so.1
# A host that must exercise the GPU fails when it cannot:
python3 scripts/hardware_tests.py run --json ~/hw/report.json --require render-node vulkan-video-encode
```

To run selected tests, name them after `--only`. This one checks the C API of
the PyroWave library you built, as CI does:

```sh
python3 scripts/hardware_tests.py run --json ~/hw/pyrowave.json \
  --pyrowave-library /tmp/pyrowave-install/lib/libpyrowave-shared.so.1 \
  --only session::stream::video::pyrowave::tests::ffi_loads_pinned_api
```

A test passes only when its harness reports exactly one passed test. Each
test is killed and failed after `--timeout` seconds (default 900); tests that
normally finish within a second carry a 120 s `timeout` in the registry, so a
hang fails quickly. `--include-informational` also runs the measurement-only
tests. Build the
pinned PyroWave library with `scripts/build-pyrowave.sh WORKDIR PREFIX`.
Point `MOONSHINE_TEST_UNSUPPORTED_RENDER_NODE` at a GPU without Vulkan Video
encode (for example ANV without `ANV_DEBUG=video-encode`) to run the
no-fallback device-selection test. Select a Vulkan driver with
`VK_DRIVER_FILES` on multi-GPU hosts. The VA-API and NVENC round trips
(`vaapi_encode_decode_matches_reference_on_gpu`,
`nvenc_encode_decode_matches_reference_on_gpu`) need the `vaapi-encode`
requirement (libva initializes on the test render node and offers an H.264 or
HEVC encoder) or `nvenc` (an NVIDIA render node, `libcuda.so.1` and
`libnvidia-encode.so.1`), plus `ffmpeg`; `MOONSHINE_TEST_E2E_FILTER` and
`MOONSHINE_TEST_E2E_FRAMES` narrow them as for the Vulkan Video round trip.

`bt601_stream_decodes_to_its_source_on_gpu` and its `vaapi_` and `nvenc_`
siblings encode what a client that asks for Rec.601 gets (see
[color range and SDR matrix](CLIENT_INTEGRATION.md#color-range-and-sdr-matrix)),
with H.264, HEVC and AV1 in both ranges. `ffmpeg` decodes each stream: the
planes must match the BT.601 reference, `ffprobe` must read BT.709 primaries,
the sRGB transfer and the SMPTE 170M matrix, and the picture converted to RGB
with the matrix the stream names must be the source again, within one or two
codes, while the BT.709 matrix must not give it back.

Run the compositor and XWayland tests from a release build on NVIDIA. They are
the regression tests for the compositor-thread teardown order (see
[architecture](ARCHITECTURE.md)): with the capture device destroyed while the
exiting compositor thread released its EGL state, eight of them hung on an
RTX 3080 in release builds, while a debug build's slower teardown passed.

The sandbox tests (requirement `sandbox`: bubblewrap that can nest) run
sandboxes named `pyroshine-test-<pid>-*` and never touch the live service's;
the XWayland tests start private
compositors. The device test creates virtual controllers through
`/dev/uhid`, and the uinput proxy's test a keyboard that sends nothing through
`/dev/uinput`. The test of the service's capabilities runs itself in a user
namespace, as a service with `CAP_SYS_NICE` would run. To check one by hand in a game or `evtest`, `moonshine-pad-test`
creates a pad and moves its sticks, buttons and touchpad. See
[drive a virtual pad without a client](NATIVE_CONTROLLERS.md#drive-a-virtual-pad-without-a-client),
also for the access it needs.

The tests of the sandbox's views and layered folders
(`sandbox::launcher::view_tests`) and of pausing need a delegated cgroup. From a
terminal, run them in a scope of their own:

```sh
systemd-run --user --scope -p Delegate=yes env MOONSHINE_TEST_SANDBOX=1 \
  cargo test -p moonshine-core --all-features view_tests -- --ignored --test-threads 1
```

CI runs every test that needs only the sandbox (`requires = ["sandbox"]` in the registry) on each
pull request, in such a scope: they need bubblewrap and user namespaces and no GPU. The other
hardware tests are listed as skipped there.

`moonshine-sandbox-test` runs any command in a sandbox. `--home`, `--short`,
`--extra`, `--folder` and `--layer` set what it sees, and `--check-layers` tells
whether this computer can layer folders.

### NVIDIA TrueHDR

The TrueHDR tests need NVIDIA's runtime, which the repository does not contain. This test downloads it
from NVIDIA (444 MB) as the server does, and checks every file against the pin. It needs no GPU:

```sh
mkdir -p ~/truehdr-test
MOONSHINE_TEST_TRUEHDR_DOWNLOAD=~/truehdr-test python3 scripts/hardware_tests.py run --only \
  true_hdr_runtime::tests::the_real_runtime_is_downloaded_and_unpacked
```

With that folder as the data folder, the converter test loads and uses the runtime on an NVIDIA GPU:

```sh
XDG_DATA_HOME=~/truehdr-test python3 scripts/hardware_tests.py run --only \
  session::stream::video::pipeline::convert::tests::true_hdr_converter_and_hevc_across_epochs_on_gpu
```

Leave `MOONSHINE_TRUEHDR_LIBRARY` unset, because it comes first. Without `XDG_DATA_HOME` the test uses what
the web interface downloaded for the same user.

## Lifecycle cycles on real hardware

`moonshine-bench --cycles N` and `--reconnect-cycles N` drive the production
backend through repeated sessions and reconnects. Each cycle checks streaming
continuity and, after every full stop, that the video port is free, the
application sandbox is stopped, no child process (XWayland) remains and no more
DMA-BUF descriptors are open than before the first session. See
[lifecycle cycles](BENCHMARKING.md#lifecycle-cycles). Restrict
`--cycle-codecs` to codecs the GPU encodes; `record_baseline.py` does so from
the probed capabilities.

## Testing beside a live service or without a toolchain

A test host may run a live Pyroshine service. Benchmarks use their own
application sandbox name (`MOONSHINE_APPLICATION_UNIT`) and network namespace, and
`record_baseline.py` refuses to measure while a live session is active; see
[benchmarking](BENCHMARKING.md#recording-an-identified-baseline).

On a host without a Rust toolchain, build on a compatible host and copy:

```sh
cargo build --release --locked -p moonshine-tools --bin moonshine-bench
cargo test --release -p moonshine-core --lib --all-features --no-run   # prints the test binary path
python3 scripts/record_baseline.py --metadata-only --allow-dirty --out /tmp/provenance
# on the test host, with scripts/ copied beside the binaries:
python3 scripts/hardware_tests.py run --test-binary ./moonshine_core-<hash> --json hw/report.json
python3 scripts/record_baseline.py --bench-binary ./moonshine-bench \
  --checkout-from provenance/manifest.json --netns --set phase0 --out baseline
```

## What counts as validation

A build or unit-test run is not hardware validation. Report the GPU, driver,
kernel and the exact checks that ran (the JSON reports record them), and list
the checks that were skipped and why. Client decode, display latency, real
networks and controllers still need a Nightjar or Moonlight client; follow the
[reconnect validation matrix](reconnect-validation.md) for those.
