# Capability inventory

What Pyroshine implements, where, and which checks cover it. Use it to find the
owning code and the test that must keep passing before changing a feature, and
to see which features still depend on manual client validation. Paths are
relative to `moonshine-core/src/` unless marked otherwise.

Status:

- **Implemented**: complete code path with automated tests and a hardware check.
- **Partial**: works with stated limits, or only part of the path is covered.
- **Unsupported**: deliberately not offered; negotiation or the probe rejects it.
- **Unverified**: implemented, but no automated or scripted hardware check
  exercises it; only a real client can confirm it.

Hardware checks name the commands in [testing](TESTING.md): `hw:<test>` is a
test run by `scripts/hardware_tests.py`, `bench` is a
[benchmark workload](BENCHMARKING.md) and `cycles` the benchmark's lifecycle
cycles. GPU-dependent features are advertised only when the startup probe
succeeds on the capture GPU, so a GPU without them rejects them rather than
failing mid-stream.

## Codecs and formats

Conventional codecs are encoded with Vulkan Video through the vendored
Pixelforge, or with VA-API or NVENC for profiles Vulkan Video cannot encode
(or when `stream.video.encoder` selects them); `session/stream/video/pipeline/`
`backend.rs` is the shared interface. The startup probe (`healthcheck/encoders.rs`
`check_codecs`, `pipeline/encode_caps.rs`, `vaapi::probe`, `nvenc::probe`)
creates each profile's encoder with the stream's constant-bitrate
configuration and advertises only those that succeed and pass the converter
self-check, recording which encoder will encode it; every other profile keeps
its reason. `healthcheck::supports_video_format` is the single
negotiation gate (`CODEC_PROFILES`). Supported GPUs and drivers are listed in
[GPU compatibility](GPU_COMPATIBILITY.md).

| Capability | Status | Code | Automated tests | Hardware check |
| --- | --- | --- | --- | --- |
| H.264 8-bit 4:2:0 | Implemented | `pipeline/conventional.rs`, `pipeline/convert.rs` | `pipeline`, `convert/tests.rs` layout/reference | `hw:encode_decode_matches_reference_on_gpu`, `hw:stream_encode_decode_matches_reference_on_gpu`, `bench` |
| Constant-bitrate rate control and the profile's maximum bitrate | Implemented: profiles without CBR are not advertised; the encoder bitrate is limited to `maxBitrate` | `pipeline/encode_caps.rs` `cbr_target`, Pixelforge patch 0008 | `encode_caps::tests`, Pixelforge `unsupported_rate_control_and_excess_bitrate_are_rejected` | `hw:encoder_rate_control_limits_on_gpu`; validation layers clean at 150 Mbps on an RTX 3080 (120 Mbps maximum) |
| Live bitrate change from the streaming client (`GET /bitrate`) | Implemented for H.264, HEVC, AV1 (encoder rate) and PyroWave (per-frame budget and send pacing) | `webserver/session.rs` `set_live_bitrate`, `manager/bitrate.rs` `client_set_bitrate`, `video/rate.rs`, `pipeline/mod.rs` | `rate::tests`, `security_tests::live_bitrate_requires_a_paired_caller_and_its_own_stream` | `bench --rate-change` (conventional path); unverified with Nightjar |
| H.264 4:4:4 (High 4:4:4 Predictive) | Implemented where the GPU advertises it | same | same | same; NVIDIA advertises it, RADV does not |
| H.264 10-bit | Unsupported | `healthcheck/codecs.rs` `supports_video_format` | `healthcheck::tests` | — |
| HEVC Main, Main10 | Implemented | same | same | same |
| HEVC RExt 4:4:4 8/10-bit | Implemented where advertised | same | same | same |
| AV1 Main 8/10-bit | Implemented where advertised (needs an AV1 encoder: e.g. RDNA3+, Ada+) | same; Pixelforge patch 0006 (coded picture grid) | same | same |
| AV1 High 4:4:4 8/10-bit | Implemented where advertised | same | same | same |
| PyroWave 4:2:0, 4:4:4, HDR10 | Implemented with the pinned library | `session/stream/video/pyrowave.rs`, `pyrowave/`, `pyrowave_protocol.rs` | `pyrowave`, `pyrowave_protocol`, ABI check in CI | `hw:ffi_loads_pinned_api`, `hw:pyrowave_imports_compositor_dmabufs_on_gpu`, `bench` |
| PyroWave SDR content in a record-framed HDR10 stream (Nightjar) | Implemented: 10-bit BT.709 frames with HDR mode off, HDR frames stay BT.2020/PQ | `pyrowave.rs` `encodes_as_hdr`, `pipeline/pyrowave.rs` | `pyrowave::tests::only_record_framed_hdr_streams_carry_sdr_frames_as_sdr` | `bench --codec pyrowave --hdr` (the benchmark frames PyroWave as Nightjar does); unverified with Nightjar |
| PyroWave limited range (Moonlight clients such as Nightjar) | Implemented: the scaler writes the requested range and the sequence header records it | `pyrowave/encode.rs`, `healthcheck/codecs.rs` `supports_video_format` | `healthcheck::codecs::tests::pyrowave_profiles_require_chroma_and_hdr_bits_in_either_range`, `rtsp::…::nightjar_pyrowave_is_accepted_in_either_range` | `bench --codec pyrowave --limited-range`; codec fork `pyrowave-c-interop-test` narrow-range cases; unverified with Nightjar |
| PyroWave critical-prefix FEC for record clients (Nightjar) | Implemented: a record frame with no protected uniform layout keeps the requested parity on its coarse prefix, detail blocks without parity | `transport/packetizer/plan.rs` `critical_layout`, `packetizer/pyrowave.rs` `critical_prefix_bytes` | `packetizer::tests::record_frames_beyond_uniform_fec_keep_parity_on_the_critical_prefix`, `critical_layout_limits`, `mapped_record_frames_find_the_critical_prefix_from_metadata` | e2e harness with Nightjar 8.0 (`CLIENT_SESSION=nightjar-session.sh`, noise source); loss on a real network unverified |
| Nightjar link speed and wireless hints for PyroWave pacing | Implemented: `x-ss-video[0].pyrowaveLinkMbps` as the client link speed, `x-rl-video[0].clientWireless` keeps bitrate pacing | `rtsp/announce.rs` `negotiated_client_link_mbps` | `rtsp::tests::client_link_speed_is_read_from_nightjars_hint` | unverified on a real wired Nightjar client |
| SDR 8-bit | Implemented | `session/stream/video/format.rs` | `format`, `rtsp::tests` | `bench` |
| SDR 10-bit (`x-moonshine-video[0].bitDepth`, or `dynamicRangeMode=1` after an explicit `hdrMode=0`) | Implemented for HEVC and AV1 | `rtsp/announce.rs` `negotiated_video_axes`, `format.rs`, `manager/session_core.rs` `requested_hdr_mode` | `rtsp::tests`, `lifecycle_tests::requested_hdr_mode_follows_the_launch_then_each_resume` | `bench` (`hevc-1080p60-10bit`); unverified with Nightjar |
| HDR10 (BT.2020/PQ) | Implemented; only native color descriptions declare HDR | `compositor/color_management.rs`, `color_management/`, `pipeline/hdr_sei.rs`, `format.rs` `validate` | `color_management`, `hdr_sei`, `format` | `hw:native_color_draw_preserves_pq_and_scales_linear_light`, `hw:invalid_native_color_constructors_…`, `bench` (`*-hdr10`); client display of HDR is unverified |
| HLG (BT.2020/ARIB STD-B67), for a client that asks | Implemented for HEVC and AV1; PyroWave cannot signal it | `session/stream/video/picture_protocol.rs`, `pipeline/shaders/convert_color.glsl`, `healthcheck/encoders.rs` `check_picture_modes` | `picture_protocol`, `convert::tests::reference_matches_published_code_values` | `hw:hlg_streams_decode_on_gpu`; client display of HLG is unverified |
| Packed 4:4:4 in a 4:2:0 HEVC or AV1 stream, SDR and HDR10 | Implemented | `session/stream/video/picture_protocol.rs`, `pipeline/shaders/convert_packed.comp`, `pipeline/picture.rs` | `picture_protocol`, `convert::tests::packed_444_…` | `hw:packed_444_streams_decode_on_gpu`, `hw:packed_444_follows_mode_and_format_changes_on_gpu`; unverified with Nightjar |
| HDR application in an SDR stream (Game Mode) | Implemented: BT.2390 highlight roll-off in composition | `compositor/color.frag`, `compositor/color_render.rs` | `color_render::tests::the_peak_is_what_the_picture_declares_within_reason`; `hdr_highlights_roll_off_in_an_sdr_picture` (GPU) | mpv with an HDR10 test picture to Nightjar 8.1, HEVC 8-bit, RX 9070 XT: twelve patches within 1 of the reference, 0.05 ms more per composed 4K frame. No game, NVIDIA or Intel run |
| Full and limited range | Implemented (PyroWave always full) | `format.rs`, `pipeline/convert.rs` | `convert/tests.rs` | `hw:converter_matches_reference_on_gpu` |
| Odd and unaligned extents | Implemented where the codec can crop | `pipeline/convert.rs`, Pixelforge patches 0001, 0003, 0005 | `video::tests::unaligned_extents_validate_…` | `hw:encode_decode_matches_reference_on_gpu` |
| Encoder selection (`stream.video.encoder`) | Implemented: per-profile choice fixed at startup, explicit choices never fall back | `pipeline/backend.rs`, `healthcheck/encoders.rs` `check_codecs`, `pipeline/setup.rs` `select_backend` | `backend::tests`, `healthcheck::tests`, `pipeline` | `bench --capabilities --encoder …` on RX 9070 XT, RTX 3080, UHD 730, Arc B390 |
| VA-API encoding (H.264; HEVC Main, Main10, 4:4:4 8/10-bit; AV1 Main 8/10-bit) | Implemented where the driver encodes the profile | `pipeline/vaapi/` (packed headers in `h264.rs`, `hevc.rs`, `av1.rs`; DMA-BUF surface import in `surface.rs`), packed 4:4:4 conversion in `convert.rs` | `vaapi` (bit writer, headers, AV1 offsets, profile map, bitrate-aware level/tier, corrupt coded buffers, entry-point fallback, slot completion after failed submissions), `padding` (iHD zero padding) | `hw:vaapi_encode_decode_matches_reference_on_gpu` on Arc B390 (7 profiles), UHD 730 (5), RX 9070 XT (5) |
| NVENC encoding (H.264 incl. 4:4:4; HEVC Main, Main10, 4:4:4 8-bit; AV1 Main 8/10-bit) | Implemented; HEVC 4:4:4 10-bit not implemented | `pipeline/nvenc/` (CUDA import of Vulkan buffers, reference invalidation) | `backend::tests`, `nvenc::tests` (color changes pending until accepted), `convert::tests` (external buffer ownership) | `hw:nvenc_encode_decode_matches_reference_on_gpu` on RTX 3080 (5 profiles; AV1 needs Ada or newer) |

## GPU vendors and device selection

There is no vendor-specific capability table in the code: every vendor goes
through the same Vulkan Video probe, and vendor differences are handled where
they occur. The verified hardware is listed in [GPU compatibility](GPU_COMPATIBILITY.md).

| Capability | Status | Code | Automated tests | Hardware check |
| --- | --- | --- | --- | --- |
| AMD (RADV) | Implemented | probe as above; CBR filler removal `pipeline/padding.rs`; AV1 grid patch 0006 | `padding` | all `hw:` GPU tests, `bench`, `cycles` |
| NVIDIA (proprietary) | Implemented | 64-texel input/DPB widths (patches 0001, 0005); NVML telemetry `gpu_sensors/nvml.rs` | `gpu_sensors::nvml::tests` | all `hw:` GPU tests, `hw:reads_an_nvidia_gpu`, `bench` (encoder utilization via `nvidia-smi`), `cycles` |
| Intel (ANV, iHD) | Implemented: conventional codecs through VA-API (needs `intel-media-driver`), PyroWave through Vulkan compute | compute-only capture context (`gpu.rs`, Pixelforge patch 0008); `pipeline/vaapi/` | Pixelforge `encode_queue_flag_without_extensions_is_not_encode_support`, `vaapi` | ANV exposes no Vulkan Video encode on Xe2/Xe3 and only with `ANV_DEBUG=video-encode` (without CBR) on Gen12. UHD 730 and Arc B390: `hw:vaapi_encode_decode_matches_reference_on_gpu`, `hw:pyrowave_imports_compositor_dmabufs_on_gpu`, PyroWave's own round-trip tests, `bench`; no real client checked |
| Capture GPU by DRM/PCI identity, no fallback | Implemented | `gpu.rs`, Pixelforge patch 0004 | `gpu::tests` | `hw:capture_device_selection_on_gpu`, `hw:capture_device_without_encode_support_never_falls_back_on_gpu` |
| Capture GPU without Vulkan Video encode | Implemented: compute-only context on the same device; PyroWave, and VA-API/NVENC where available | `gpu.rs` `capture_context`, `encode_status`; Pixelforge patch 0008 | `gpu::tests`, `healthcheck::tests` | `hw:capture_device_without_encode_support_never_falls_back_on_gpu` (UHD 730 beside an RTX 3080; Arc B390 alone) |
| GPU telemetry (busy, engines, power) | Implemented; NVIDIA via NVML only (no DRM fdinfo) | `gpu_sensors/` | `gpu_sensors` | `hw:reads_this_hosts_gpus` |

## Capture and pacing

| Capability | Status | Code | Automated tests | Hardware check |
| --- | --- | --- | --- | --- |
| Direct DMA-BUF export of the application's buffer | Implemented | `compositor/capture.rs` (`DirectReject`), `compositor/state/direct.rs`, `capture/frame.rs` | `compositor::capture::tests`, `frame::tests` | `bench` (`capture.direct`), `hw:gpu_import_after_source_owner_teardown_and_fd_reuse` |
| Late composition (cursor, Steam notification drawn by the converter) | Implemented | `compositor/cursor.rs`, `pipeline/convert.rs` | `cursor::*_tests`, `convert/tests.rs` | `bench` (`hevc-1080p60-cursor`, `capture.direct_late`) |
| Composited GLES fallback | Implemented | `compositor/state/export.rs`, `compositor/scaling.rs` | `scaling::tests`, `state::output_scale::tests` | `bench` (`*-composited`) |
| Fixed-rate capture | Implemented | `capture/mod.rs` `CapturePacing::Fixed`, `compositor/capture.rs`, `capture/admission.rs` | `capture::cadence_tests`, `admission::tests` | `bench` (pacing) |
| VRR-aware (presentation-driven) capture | Implemented; client-side VRR presentation is unverified here | `CapturePacing::Vrr`, `PresentationLimiter` | `cadence_tests`, `lifecycle_tests::capture_pacing_follows_each_generations_vrr_request` | `bench --vrr` (`hevc-1080p120-vrr`), `cycles --vrr` |
| Bounded capture admission and GPU completion | Implemented | `capture/admission.rs`, `pipeline/credits.rs` | `admission::tests`, `pipeline` | `bench` (frame age, outstanding) |

## Transport

| Capability | Status | Code | Automated tests | Hardware check |
| --- | --- | --- | --- | --- |
| Video packetization (RTP + NV header) | Implemented | `session/stream/video/transport/packetizer.rs`, `shard_batch.rs` | `packetizer` (byte-exact fingerprints), `shard_batch` | `bench` |
| Video encryption (AES-GCM, per-generation keys) | Implemented | `transport/packetizer/encryption.rs`, `session/keys.rs` | `packetizer`, `keys::tests` | `bench --encrypt-video` |
| Video FEC (off/fixed/auto) | Implemented | `session/stream/video/transport/fec.rs` | `fec` | `bench --fec-mode auto` |
| GSO batching and send pacing | Implemented | `gso_socket.rs`, `pacing_timer.rs` | `gso_socket` | `bench` (transport summary) |
| Endpoint discovery bound to the authorized generation | Implemented | `session/authorization.rs`, `video/transport/delivery.rs` | `authorization::tests`, `video::tests::endpoint_discovery_is_bound_…` | `cycles` |
| Audio encryption and FEC | Implemented | `session/stream/audio/` | `audio::tests` | — (needs a client) |
| Physical-network behavior (loss, congestion, client decode) | Unverified | — | — | client [reconnect matrix](reconnect-validation.md) |

## Session, application, input and audio lifecycle

| Capability | Status | Code | Automated tests | Hardware check |
| --- | --- | --- | --- | --- |
| Launch, stream start, stop, relaunch | Implemented | `session/manager.rs`, `session/lifecycle.rs` | `lifecycle_tests` (100 full cycles, every transition held/cancelled/failed) | `cycles` |
| Reconnect, unchanged and with changed codec/resolution/FPS/bitrate/HDR/chroma/audio | Implemented | `manager/reconnect.rs` resume plans, `pipeline/epoch.rs` | `lifecycle_tests::hundred_reconnect_cycles_alternate_every_negotiated_axis` | `cycles --reconnect-cycles` |
| Client roaming (`x-rl-roaming:1`) | Implemented | `stream/control/roaming.rs`, `authorization.rs` `ClientMover`, `vendor/tokio-enet-patches/0004` | `roaming::tests` (known answers, replay, reused keys, limits, mutations), `a_client_moves_to_the_address_it_proves`, `a_flood_of_forged_requests_does_not_hold_a_silent_client`, `a_moved_client_negotiates_only_over_encrypted_rtsp`, `a_moved_client_is_admitted_from_its_new_address_only`, `a_stream_does_not_roam_out_of_its_encryption` | Nightjar 8.1 on Linux with its address replaced during a stream, HEVC and PyroWave; unencrypted LAN to WAN refused and resumed encrypted. No phone, no real Wi-Fi or mobile network |
| Stale generations and completed sessions cannot affect newer ones | Implemented | `manager/state.rs` (`is_current`), `manager/teardown.rs`, `authorization.rs` | `stale_generation_cannot_commit`, `completed_session_cannot_affect_its_successor`, `stale_peer_cannot_detach_its_replacement` | — |
| Cancellation during startup, service shutdown | Implemented | `manager.rs` | `stop_cancels_every_transition_await`, `service_shutdown_during_every_transition_completes` | — |
| Capture backend start, readiness, failure and release | Implemented | `session/capture/mod.rs` (`start_capture_thread`, `CaptureSource`, `LiveCapture`) | `session::capture::tests` (mock backends: init failure, panic, cancellation, ready timeout, exit after readiness, refused start, GPU hold released after thread-local state) | `compositor::xwayland_tests` (`hw:`), `cycles` |
| Managed desktop takeover on existing Wayland session | Implemented: native KDE/GNOME adapters, SDR, physical-output disable/restore, grace and remote audio | `desktop/`, `capture/portal/`, `audio/desktop.rs`, `audio/desktop/` | `desktop::guard::tests`, `desktop::grace::tests`, `lifecycle_tests::desktop_mode`, protected management routes and Home page tests (`Dashboard.test.tsx`) | Physical KDE/GNOME acceptance outstanding; [matrix](DESKTOP_MODE.md#validation) |
| Encoder initialization failure, encoder/device loss | Implemented (teardown) | `pipeline/failure.rs`, watchdog in `manager/teardown.rs` | `failure_of_each_transition_…`, `watchdog_triggered_cleanup_completes`, `pipeline::tests::encoder_failures_are_classified_by_recovery`, `device_lost_is_detected_by_driver_result` | — (no safe way to induce device loss) |
| Application sandbox stop exactly once; failed or hung stops not reported idle | Implemented | `session/application.rs`, `application/exit.rs`, `sandbox/launcher.rs`, `sandbox/launcher/`, `manager.rs` | `every_application_unit_is_stopped_exactly_once`, `failed_application_stop_is_not_reported_idle`, `application::tests` | `hw:sandbox_stop_establishes_termination`, `hw:sandbox_launch_failures_and_exits_report_the_exit_status`, `cycles` |
| Game Mode application sandbox: only the session's pads, own PID namespace and user manager, uinput proxy, profiles | Implemented (from upstream Moonshine) | `sandbox/` | `sandbox::*::tests`, `application::tests` | `hw:sandbox_*`, `moonshine-sandbox-test`; Steam Input, Deck and DualSense in the sandbox, and NVIDIA, still to check on hardware |
| Release of workers, sockets, XWayland, DMA-BUFs after stop | Implemented | `lifecycle.rs` worker guards, `compositor/xwayland_process.rs` | `teardown_waits_for_delayed_workers_…`, `xwayland_process::tests`, socket tests in `video`/`audio` | `cycles` (port, unit, children, DMA-BUF descriptors), `hw:gpu_import_after_source_owner_teardown_and_fd_reuse` |
| Host-confirmed application replacement (Vibepollo's 410 confirmation, Nightjar) | Implemented | `webserver/replacement.rs`, `manager/teardown.rs` `stop_session_if_application` | `security_tests::launch_replacement_needs_a_matching_repeat_within_the_window`, `launch_of_another_application_asks_for_confirmation_first` | Unverified with Nightjar |
| Retained application across disconnects | Implemented | `manager.rs`, `status.rs` | `retained_session_reports_current_authorized_client`, `foreground_changes_are_session_scoped_…`, `control::tests::enet::clean_disconnect_detaches_…`, `silent_peer_is_detached_without_stopping_the_session` | `cycles --reconnect-cycles` |
| Controllers persist across reconnects | Implemented | `session/stream/control/input/` (`gamepads.rs`, `slot.rs`, `ownership.rs`) | `peer_replacement_keeps_the_device_but_revokes_state_and_feedback`, `input_without_arrival_rebinds_a_retained_device`, `owner_reset_orders_…` | `hw:native_devices_join_their_threads_on_destruction`; client controllers unverified here |
| Nightjar controller identities (`ControllerIdentityVersion` 1, input `0x55000080`) | Implemented: the next arrival of that controller takes the native model from its VID/PID | `control/input/gamepad.rs` `ControllerIdentity`, `gamepads.rs` | `gamepad::…::controller_identities_select_the_native_models`, `controller_identity_parses_nightjars_layout`, `ownership_tests::controller_identities_name_the_next_arrival_of_their_controller`, `security_tests::serverinfo_advertises_integration_versions` | physical Elite, Edge and Deck through Nightjar unverified |
| Native API: capabilities, library, session, disconnect, end, close and pause (`NativeApiVersion` 1) | Implemented | `webserver/native_api.rs`, `session/manager/client_view.rs` | `native_api::tests`, `native_api_tests`, `enet::a_dismissed_client_leaves_the_session_running` | Nightjar 8.1 on Linux and on an Android 15 emulator: Games page, play, pause and resume, disconnect, end session, resume, quit; Desktop Mode, two devices at once and a real Android device not checked |
| Play times and collections in the library (Steam, Lutris) | Implemented | `app_scanner/play_data.rs` | `play_data::tests`, `native_api::tests::games_carry_what_their_launcher_knows` | A Steam library of 69 games in Nightjar 8.1 on Linux |
| Sound on the PC too (Game Mode) | Implemented | `session/stream/audio/speakers.rs` | `speakers::tests`, `a_client_hears_the_sound_on_the_pc_after_a_launch_and_a_resume` | Nightjar 8.1 with PipeWire 1.6.12 and a virtual output: 5.9 s recorded without a gap or click. No real speakers, no PulseAudio daemon |
| Night mode and headphone surround | Implemented | `session/stream/audio/listening.rs`, `night.rs`, `headphones.rs`; `webserver/listening.rs` | `audio::listening::tests`, `audio::night::tests`, `audio::headphones::tests`, `listening_needs_the_clients_own_stream` | Recorded from Nightjar 8.1: night mode shrank 37 dB between a quiet and a loud tone to 25 dB; a left side speaker reached the right ear 6 dB softer and 0.67 ms later. No listening test |
| Size and frame rate changed during a stream (Game Mode, not PyroWave) | Implemented | `session/live_mode.rs`, `session/manager/live_mode.rs`, `session/stream/video/pipeline/` (`Handover`) | `a_client_changes_its_mode_during_the_stream`, `mode_requests_settle_and_are_spaced`, `another_encoder_goes_on_with_the_clients_numbers` | Nightjar 8.1, HEVC and AV1 on a Radeon RX 9070 XT: switch in 7 to 17 ms, no lost frame, dropouts after it recovered without a key frame; an 8192x8192 request kept the old mode |
| Still pictures sharpened at once (not PyroWave) | Implemented | `session/stream/video/pipeline/still.rs` | `still::tests` | HEVC at 6 Mb/s on a Radeon RX 9070 XT, a detailed zoom that stops: error against the source 12.6 within a second (before: 24.0, and 18.3 after seven seconds) |
| Bitrate that adapts to the network | Implemented (off by default) | `session/stream/video/adaptation/`, `session/stream/control/network.rs` | `adaptation::sim`, `control::network::tests` | Nightjar 8.1 on a simulated link: HEVC 20 Mb/s on 8 Mb/s for 13 s stayed at 60 FPS with one short interruption, against 13 s without a picture when off; encrypted PyroWave 300 Mb/s on 150 Mb/s lost no frame. No real Wi-Fi |
| Error correction chosen by the client | Implemented (not PyroWave) | `session/stream/video/transport/fec.rs` (`FecChoice`, `LossReport`) | `transport::fec::tests`, `a_client_chooses_its_error_correction` | Nightjar 8.1, HEVC 20 Mb/s with 4% packet loss for 14 s: Automatic settled at 18% and lost no frame |
| Recovery from frames the client confirmed | Implemented (Vulkan Video) | `session/stream/video/pipeline/recovery.rs`, `backend.rs` | `recovery::tests`, `a_frame_the_client_should_confirm_is_marked_in_every_packet` | HEVC on a Radeon RX 9070 XT to Nightjar 8.1: ten 150 ms dropouts, none needed a key frame; without it all did |
| Clipboard shared with a permitted client (Game Mode) | Implemented | `session/compositor/clipboard.rs`, `session/stream/control/clipboard.rs`, `webserver/clipboard.rs` | `clipboard::tests` in each, `native_api_tests::the_clipboard_is_for_a_permitted_client_that_streams` | GTK test applications on X11 and Wayland, with Nightjar 8.1 on Linux |
| Clipboard shared with a permitted client (Desktop Mode) | Unsupported | `session/capture/portal/mod.rs` | — | — |
| Commands named by the operator, run by a permitted client | Implemented | `session/stream/control/pc_commands.rs` | `pc_commands::tests`, `native_api_tests::pc_commands_are_named_only_to_clients_that_may_run_them` | From Nightjar 8.1's Control Center on Linux |
| Late frames by stage, for a client that asks (Stream Doctor) | Implemented | `session/doctor.rs`, `webserver/stream_doctor.rs` | `doctor::tests`, `stream_doctor::tests` | A smooth HEVC stream to Nightjar 8.1 on Linux, with the remedy applied and undone; never a stream that stuttered |
| Pairing with a link or QR code | Implemented | `clients/invitation.rs` | `invitation::tests`, `device_approval_tests::a_link_pairs_one_client_without_a_pin` | The link in Nightjar 8.1 on Linux; the code decoded from a screenshot, never by a phone |
| Approval of a new client by a paired one | Implemented | `clients/approval.rs`, `webserver/device_approval.rs` | `device_approval_tests`, `approval::tests` | Two Nightjar 8.1 clients on Linux |
| Continue a game on another device | Implemented | `session/manager/client_view.rs` | `lifecycle_tests::a_client_makes_way_for_the_one_that_continues`, `client_view::tests`, `native_api::tests::another_devices_game_can_be_continued_here` | Two Nightjar 8.1 clients on Linux, both ways |
| Sleep, hibernate, restart and shut down for a permitted client | Implemented | `power.rs`, `webserver/power.rs` | `power::tests`, `native_api::tests::restart_and_shutdown_need_the_permission_a_token_and_an_idle_pc`, `sleep_follows_vibepollos_requests` (with a fake logind) | Nightjar 8.1 on Linux against a fake logind; never a real sleep or shutdown |
| Pads made before the application starts (`ControllerPreparation`, `rlControllers`) and the client's pad choice (`GamepadOverrideVersion` 1, `rlGamepad`) | Implemented; pads at the launch in Game Mode | `control/input/gamepads.rs`, `control/input/gamepad.rs` | `ownership_tests::pads_made_at_the_launch_are_taken_by_their_controllers`, `the_clients_pad_comes_before_the_hosts` | Nightjar 8.1 on Linux with an emulated Xbox controller; games, Android and several controllers not checked |
| Pen input with pressure, tilt and barrel roll (`PenBarrelRollVersion` 1, input packet `0x5500000B`) | Implemented in Game Mode | `control/input/touch.rs`, `compositor/input.rs` | `touch::tests` | `hw:a_pen_and_its_barrel_roll_reach_applications` (X11); no real pen or client checked |
| Keymap of the client's keyboard (`KeyboardLayoutVersion` 1, control `0x553E`) | Implemented in Game Mode, with `compositor.keyboard.layout = "client"` | `compositor/keyboard.rs`, `control/keyboard_layout.rs` | `keyboard_layout::tests`, `keyboard_tests` | `hw:the_keymap_follows_the_clients_keyboard`; Nightjar 8.1 on Linux with a German layout and an X11 program; Windows, Wine and native Wayland programs not checked |
| Launch curtain (`LaunchCurtainVersion` 1, control `0x5548`) | Implemented in Game Mode, off by default | `control/launch_curtain.rs` | `launch_curtain::tests`, `enet::the_launch_curtain_follows_the_window_for_a_client_that_asked` | Nightjar 8.1 on Linux with an X11 test program that starts slowly, and with Steam at its sign-in; a signed-in Steam game and Android not checked |
| Ending a session whose client stays away (`stream.close_after_disconnect_secs`) | Implemented in Game Mode, off by default | `session/manager/away.rs` | `away::tests`, `a_session_whose_client_stays_away_ends` | Nightjar 8.1 on Linux losing its connection, also with the application paused, and a launch afterwards |
| Pausing the application, from the client (`QuickSuspendVersion` 1, control `0x554B`) or after a disconnect (`stream.pause_after_disconnect_secs`) | Implemented in Game Mode, for a sandbox with its own cgroup | `sandbox/freezer.rs`, `session/pause.rs`, `control/pause.rs` | `freezer::tests`, `pause::tests`, `enet::a_paused_game_gets_no_input_and_runs_for_the_next_stream`, `enet::an_abandoned_game_is_paused_until_the_next_stream` | `hw:a_paused_application_stands_still_and_exits_cleanly`; pause and resume from Nightjar 8.1's menu on Linux, and a reconnect while paused, with an X11 test program; real games, Steam and Proton not checked |
| Pointer drawn by the client, and Nightjar's automatic mouse mode (`CursorShapeVersion` 3, control `0x5540`–`0x5542`) | Implemented in Game Mode | `extensions.rs`, `capture/cursor.rs`, `compositor/client_cursor.rs`, `control/cursor.rs` | `cursor::tests`, `client_cursor::tests`, `enet::the_pointer_is_separate_only_while_the_client_draws_it` | `hw:a_client_that_draws_the_pointer_follows_the_application`; Nightjar 8.1 on Linux with X11 and Proton test programs (menu, confined, mouse look) under Wine's X11 and Wayland drivers on an RX 9070 XT; real games, Steam Big Picture, Android, and scaled games not checked |
| Host readings for Nightjar's statistics overlay (`captureTiming`, control `0x5510`/`0x5536`/`0x5537`/`0x553D`, `/api/hardware-metrics`) | Implemented for every codec | `extensions.rs`, `control/overlay.rs`, `video/pipeline_rates.rs`, `transport/rtp_clock.rs` `MediaClock`, `hardware_metrics.rs` | `overlay::tests`, `pipeline_rates::tests`, `enet::the_overlay_is_answered_per_client`, `packetizer::tests::capture_times_*`, `hardware_metrics_need_the_callers_own_stream` | Nightjar 8.1 on Linux with HEVC and PyroWave on an RX 9070 XT, also after a resume and a codec change; Android, NVIDIA, Intel and Desktop Mode not checked |
| Audio capture (embedded Pulse server) and reconnect | Implemented | `session/stream/audio/` | `audio::tests` (epochs, ordered activation, 100 real sessions), `pulse_server` | `hw:real_pulse_clients_play_every_layout_and_may_vanish` |
| Client microphone (Apollo wire format) | Implemented: Pulse source in Game Mode, PipeWire source in Desktop Mode | `audio/microphone.rs`, `pulse_server/record.rs`, `audio/desktop.rs`, `rtsp.rs` | `microphone::tests`, `record::tests`, `rtsp` microphone offer | `hw:real_pulse_clients_record_the_microphone`; real Nightjar client outstanding |
| Optional frame limiting of launched applications (Proton DXVK/vkd3d-proton or MangoHud) | Implemented, off by default | `session/frame_limit.rs`, `session/application.rs` | `frame_limit::tests` (resolution, user values win, one limiter, MangoHud detection and fallback), `config::tests`, `application::tests` (disabled adds nothing), schema tests | `bench --frame-limit` with vkcube MAILBOX through MangoHud on RX 9070 XT (fixed and VRR capture, reconnect cycles); the Proton path and real games not measured |
| Application catalog: automatic Steam/Lutris/Heroic/Epic/Bottles/Faugus/desktop discovery, stable IDs, visibility | Implemented | `app_scanner/` (`service.rs`, `catalog.rs`, `identity.rs`, `watch.rs`) | `app_scanner::service::tests` (installs, removals, renames, library folders, unavailable storage, corrupt metadata, restarts, debouncing), `identity::tests` (legacy IDs, persistence, interrupted saves), `catalog::tests`, `webserver::security_tests::catalog_refresh_during_an_active_stream_leaves_it_untouched` | `moonshine-library --follow` against real launchers; Lutris, Heroic, Bottles and Faugus on real installs unverified here |

## Management

| Capability | Status | Code | Automated tests | Hardware check |
| --- | --- | --- | --- | --- |
| Web management interface: API, SSE, static files | Implemented | `management/web/`, `management/ops.rs`, `management/hub.rs`, `web/` | `management::web::tests` (real listener), `web::http::tests`, `web::assets::tests`, `hub::tests`, frontend `npm test` | Live against an isolated instance: setup, pairing approval, settings conflict, restart recovery, phone layout (Chromium); Firefox sign-in page only |
| Permissions per paired client, session ownership | Implemented | `state.rs`, `clients.rs` `set_permissions`, `session/manager/` (`SessionScope`), `session/stream/control/input/` | `permissions_protect_another_clients_session`, `a_scoped_client_acts_only_on_its_own_session`, `permissions_follow_the_session_owner`, `permissions_apply_to_the_running_stream`, `permissions_store_differences_and_end_with_trust` | e2e harness with Nightjar 8.1 (refused launch, live change, resume); a second real device unverified |
| Stream settings per paired client | Implemented | `clients/settings.rs`, `state.rs`, `webserver/session.rs` `grant_options`, `rtsp/announce.rs`, `session/frame_limit.rs` | `clients::settings::tests`, `settings_are_kept_per_client_and_end_with_trust`, `a_clients_settings_travel_with_its_request`, `a_clients_limit_replaces_the_default` | Nightjar 8.1, HEVC: bitrate limit, adaptation on a narrowed link, frame limit and night mode, each also changed for a reconnect. Headphone surround and PyroWave not run |
| Settings backup and restore | Implemented | `management/backup.rs`, `app_scanner/identity.rs` `restore_hidden` | `backup::tests`, `a_backup_restores_the_settings_after_a_check`, `restored_choices_apply_to_known_and_later_applications` | In a browser against an isolated instance: check, restore and undo. No second PC |
| Administrator authentication and HTTP protections | Implemented | `management/auth.rs`, `management/web/http.rs` | `auth::tests` (setup codes, hashing, expiry, revocation, lockout, damaged file), `web::tests` (CSRF, Origin, Host, body limits, rate limit, sign-out) | Live probes: rebinding Host, forged cookie, cross-site and form posts, path traversal |
| Session history | Implemented | `management/history.rs`, `management/timeline.rs` | `history::tests` (recorder, retention, pagination, interrupted sessions, damaged database, unwritable storage, timeline column, checkpoints, FEC summary), `timeline::tests` (bounds, extremes, gaps), `counters::tests`, `findings::tests` (client loss, host queue drops) | Timeline and FEC loss recorded from a real Wi-Fi stream (2026-12-02); network counts not yet from a real stream |
| Release notifications | Implemented, off by default | `management/updates.rs` | `updates::tests` (semver precedence, channels, link validation, failures, install detection) | GitHub request not exercised in tests |
| Desktop tray | Implemented | `src/tray/` | `tray` tests (routes, addresses, activation tokens, session detection, launcher session identity and restart backoff, attach supervision, icons) | KDE Plasma 6 Wayland: icon state, notification replacement, portal launch, hide, crash and server-restart recovery; End Session with a live stream and GNOME not checked |

## Known gaps

- The benchmark has no Moonlight client: client decode, display latency, ENet
  control, controller feedback and audio playback need the
  [reconnect validation matrix](reconnect-validation.md) with a real client.
- GPU device loss and encoder failures are covered by classification and
  teardown tests, not by inducing a real device loss.
- Intel hosts encode H.264/HEVC/AV1 through VA-API (Mesa's ANV offers no
  usable Vulkan Video encoder; see [GPU compatibility](GPU_COMPATIBILITY.md)).
  The VA-API and NVENC encoders are covered by GPU encode/decode round trips
  and benchmarks; a real client has not streamed from them, nor from an
  Intel host.
