//! One benchmark run: a real session streamed to a local client.

use std::io::{BufWriter, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use moonshine_core::ShutdownReason;
use moonshine_core::config::{ApplicationConfig, DesktopConfig, SessionMode};
use moonshine_core::healthcheck::Capabilities;
use moonshine_core::session::compositor::{CaptureMode, CompositorConfig};
use moonshine_core::session::manager::{SessionManager, SessionManagerConfig};
use moonshine_core::session::stream::audio::{AudioChannels, AudioConfig, AudioStreamConfig, AudioStreamContext};
use moonshine_core::session::stream::control::ControlStreamConfig;
use moonshine_core::session::stream::video::{
	ConversionQueueMode, FecMode, FrameStats, NegotiatedVideoFormat, PyroWaveQueueMode, VideoCodec, VideoStreamConfig,
	VideoStreamContext,
};
use moonshine_core::session::{RemoteInputKey, RemoteInputKeyId, SessionContext, SessionKeyData, SessionKeys};
use tokio::net::UdpSocket;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use super::detach::detach_measurement;
use super::report::{ArrivalTrace, DeviceBusySampler, ProcessSnapshot};
use super::stats::{StatsAccumulator, StatsSummary};
use super::{
	Args, STREAM_TIMEOUT_SECS, bench_pointer, boxed_error, encoder_preference, frame_limit, parse_codec,
	parse_resolution, report, selected_format,
};

type BoxError = Box<dyn std::error::Error>;

/// The default video port, where the benchmark's client is discovered.
pub(super) const VIDEO_ADDRESS: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 47998);

/// Far enough in the future to never be reached.
const FOREVER: Duration = Duration::from_secs(86400 * 365 * 100);

/// What one run streams; everything else comes from the command line.
pub(super) struct Workload {
	/// The matrix's name for the resolution.
	pub label: &'static str,
	pub resolution: String,
	pub fps: u32,
	pub codec: String,
	/// Seconds; 0 runs until interrupted.
	pub duration: u64,
}

pub(super) struct BenchmarkReport {
	pub summary: Option<StatsSummary>,
	pub interrupted: bool,
	/// The `--json` record of this run.
	pub record: serde_json::Value,
}

impl Workload {
	/// The workload's record, with the negotiated format once it is known.
	fn record(&self, args: &Args, format: Option<NegotiatedVideoFormat>) -> serde_json::Value {
		serde_json::json!({
			"codec": self.codec,
			"resolution": self.resolution,
			"fps": self.fps,
			"bitrate_bps": args.bitrate,
			"rate_changes": args.rate_change,
			"chroma": format.map(|format| format.chroma.to_string()).unwrap_or_else(|| args.chroma.clone()),
			"bit_depth": format.map(|format| format.bit_depth.bits()),
			"range": format.map(|format| format!("{:?}", format.range).to_lowercase()),
			"hdr": args.hdr,
			"auto_hdr_backend": args.auto_hdr_backend,
			"hdr10_plus": args.hdr10_plus,
			"dolby_vision81": args.dolby_vision81,
			"encoder": if self.codec == "pyrowave" { "pyrowave".to_string() } else { args.encoder.clone() },
			"capture_mode": if args.composited { "composited" } else { "auto" },
			"vrr": args.vrr,
			"cursor": args.cursor,
			"encrypt_video": args.encrypt_video,
			"fec_mode": args.fec_mode,
			"fec_percentage": args.fec_percentage,
			"minimum_fec_packets": args.minimum_fec_packets,
			"packet_size": args.packet_size,
			"host_link_mbps": args.host_link_mbps,
			"client_link_mbps": args.client_link_mbps,
			"conversion_queue": args.conversion_queue,
			"fec_threads": args.fec_threads,
			"detached_frame_rate": args.detached_frame_rate,
			"late_frame_callbacks": args.late_frame_callbacks,
			"pyrowave_queue": args.pyrowave_queue,
			"duration_s": self.duration,
			"warmup_s": args.warmup,
			"command": args.command,
		})
	}

	/// The `--json` record of a run that failed.
	pub fn failed(&self, args: &Args, err: &dyn std::fmt::Display) -> serde_json::Value {
		serde_json::json!({
			"workload": self.record(args, None),
			"status": "failed",
			"error": err.to_string(),
		})
	}
}

pub(super) async fn run_benchmark(
	args: &Args,
	workload: &Workload,
	capabilities: Option<&Capabilities>,
) -> Result<BenchmarkReport, BoxError> {
	let resolution = parse_resolution(&workload.resolution).map_err(boxed_error)?;
	let format = selected_format(args, parse_codec(&workload.codec))?;
	if let Some(reason) = capabilities.and_then(|capabilities| report::unsupported_reason(capabilities, format)) {
		tracing::warn!(
			resolution = workload.resolution,
			target_fps = workload.fps,
			codec = workload.codec,
			reason,
			"Skipping unsupported workload"
		);
		return Ok(BenchmarkReport {
			summary: None,
			interrupted: false,
			record: serde_json::json!({
				"workload": workload.record(args, Some(format)),
				"status": "unsupported",
				"reason": reason,
			}),
		});
	}
	log_workload(args, workload, format);

	let shutdown = ShutdownManager::<ShutdownReason>::new();
	let session = SessionManager::new(manager_config(args, capabilities)?, shutdown.clone())
		.map_err(|error| boxed_error(error.to_string()))?;
	let stats = session.bench_stats_receiver();
	let contexts = (video_context(args, workload, resolution, format), audio_context());

	tracing::info!("Initializing session...");
	session
		.initialize_session(session_context(args, workload, resolution))
		.await
		.map_err(|_| boxed_error("Failed to initialize session"))?;
	let measured = async {
		start(args, &session, contexts.clone()).await?;
		measure(args, workload, format, &session, stats, contexts).await
	}
	.await;
	tracing::info!("Stopping session...");
	let _ = session.stop_session().await;
	tracing::info!("Done.");
	measured
}

fn log_workload(args: &Args, workload: &Workload, format: NegotiatedVideoFormat) {
	tracing::info!("Starting Moonshine benchmark");
	tracing::info!("  command:    {}", args.command.join(" "));
	tracing::info!("  resolution: {}", workload.resolution);
	tracing::info!("  fps:        {}", workload.fps);
	tracing::info!("  bitrate:    {} bps", args.bitrate);
	tracing::info!("  codec:      {}", workload.codec);
	tracing::info!("  chroma:     {}", format.chroma);
	tracing::info!("  bit depth:  {}", format.bit_depth.bits());
	tracing::info!("  range:      {:?}", format.range);
	tracing::info!("  hdr:        {}", args.hdr);
	if workload.duration == 0 {
		tracing::info!("  duration:   infinite");
	} else {
		tracing::info!("  duration:   {}s", workload.duration);
	}
	tracing::info!("  warmup:     {}s", args.warmup);
}

fn manager_config(args: &Args, capabilities: Option<&Capabilities>) -> Result<SessionManagerConfig, BoxError> {
	Ok(SessionManagerConfig {
		compositor: CompositorConfig {
			capture_mode: if args.composited {
				CaptureMode::Composited
			} else {
				CaptureMode::Auto
			},
			bench_pointer: bench_pointer(args),
			detached_frame_rate: args.detached_frame_rate,
			late_frame_callbacks: args.late_frame_callbacks,
			..Default::default()
		},
		// `--desktop` encodes with the same preference; Desktop Mode has its own setting.
		desktop: DesktopConfig {
			encoder: encoder_preference(args),
			..Default::default()
		},
		video: VideoStreamConfig {
			fec_percentage: args.fec_percentage,
			fec_mode: match args.fec_mode.as_str() {
				"off" => FecMode::Off,
				"auto" => FecMode::Auto,
				_ => FecMode::Fixed,
			},
			conversion_queue: match args.conversion_queue.as_str() {
				"graphics" => ConversionQueueMode::Graphics,
				"compute" => ConversionQueueMode::Compute,
				_ => ConversionQueueMode::Auto,
			},
			pyrowave_queue: match args.pyrowave_queue.as_str() {
				"graphics" => PyroWaveQueueMode::Graphics,
				"compute" => PyroWaveQueueMode::Compute,
				_ => PyroWaveQueueMode::Auto,
			},
			encoder: encoder_preference(args),
			fec_threads: args.fec_threads,
			..Default::default()
		},
		audio: AudioStreamConfig {
			port: 0,
			microphone: false,
			..Default::default()
		},
		control: ControlStreamConfig {
			port: 0,
			..Default::default()
		},
		address: Ipv4Addr::LOCALHOST.to_string(),
		stream_timeout: Duration::from_secs(STREAM_TIMEOUT_SECS),
		inhibit_sleep: false,
		frame_limit: frame_limit(args)?,
		// The probed backend per profile, as the server uses it.
		encoder_table: capabilities
			.map(|capabilities| capabilities.gpu.encoder_table())
			.unwrap_or_default(),
		..Default::default()
	})
}

fn session_context(args: &Args, workload: &Workload, resolution: (u32, u32)) -> SessionContext {
	use moonshine_core::session::auto_hdr::{AutoHdrBackend, AutoHdrConfig, AutoHdrMode};
	let auto_hdr = args
		.auto_hdr_backend
		.as_deref()
		.map_or_else(AutoHdrConfig::default, |choice| AutoHdrConfig {
			auto_hdr_mode: Some(AutoHdrMode::ExplicitSdr),
			auto_hdr_backend: Some(match choice {
				"true_hdr" => AutoHdrBackend::TrueHdr,
				"vulkan_itm" => AutoHdrBackend::VulkanItm,
				_ => AutoHdrBackend::Auto,
			}),
			..Default::default()
		});
	SessionContext {
		application: ApplicationConfig {
			title: "bench".to_string(),
			mode: if args.desktop {
				SessionMode::Desktop
			} else {
				SessionMode::Game
			},
			command: args.command.clone(),
			profile: args.profile.clone(),
			auto_hdr,
			..Default::default()
		},
		application_id: 1,
		launch_metadata: Default::default(),
		resolution,
		refresh_rate: workload.fps,
		keys: SessionKeys::Keys(SessionKeyData::new(
			RemoteInputKey::from_bytes([0; 16]),
			RemoteInputKeyId::new(0),
		)),
		audio_channels: AudioChannels::Stereo,
		audio_channel_mask: 0x3,
		hdr: args.hdr,
		hdr_mode: None,
		output_luminance: None,
		// The benchmark is the local client: it discovers the video endpoint
		// with a legacy PING from loopback.
		client_ip: Ipv4Addr::LOCALHOST.into(),
		client_identity: None,
		options: moonshine_core::session::ClientOptions::with_vrr(args.vrr),
		browser: None,
	}
}

fn video_context(
	args: &Args,
	workload: &Workload,
	(width, height): (u32, u32),
	format: NegotiatedVideoFormat,
) -> VideoStreamContext {
	let pyrowave = format.codec == VideoCodec::PyroWave;
	let mut context = VideoStreamContext {
		packed_chroma: false,
		hdr10_plus: args.hdr10_plus,
		dolby_vision: args
			.dolby_vision81
			.then_some(moonshine_core::session::stream::video::DolbyVisionProfile::Pq),
		output_luminance: None,
		auto_hdr_permission: if args.auto_hdr_backend.is_some() {
			moonshine_core::session::auto_hdr::ClientPermission::Allow
		} else {
			Default::default()
		},
		// PyroWave is framed as Nightjar negotiates it: records, with SDR frames of
		// an HDR stream sent as SDR.
		pyrowave_sdr_as_sdr: pyrowave,
		pyrowave_dialect: pyrowave
			.then_some(moonshine_core::session::stream::video::pyrowave_protocol::PyroWaveDialect::RecordFramed),
		width,
		height,
		fps: workload.fps,
		packet_size: args.packet_size,
		bitrate: args.bitrate,
		minimum_fec_packets: args.minimum_fec_packets,
		qos: false,
		format,
		max_reference_frames: 1,
		acknowledged_references: false,
		adaptive_bitrate: false,
		fec_choice: Default::default(),
		encrypt_video: args.encrypt_video,
		capture_timing: false,
		link_mbps: args.host_link_mbps,
		client_link_mbps: args.client_link_mbps,
		pacing_link_mbps: 0,
		measured_pace_mbps: 0,
	};
	context.pace_by_link(VideoStreamConfig::default().pyrowave_pacing);
	context
}

fn audio_context() -> AudioStreamContext {
	AudioStreamContext {
		// Negotiation accepts only the 5/10 ms durations the mixer implements;
		// 5 ms is what Moonlight requests (and what 20 previously fell back to).
		packet_duration_ms: 5,
		qos: false,
		audio_config: AudioConfig::default(),
		encrypt_audio: false,
		listening: Default::default(),
		sound_on_pc: false,
		..Default::default()
	}
}

/// Launch the application and start its streams. The caller stops the session.
async fn start(
	args: &Args,
	session: &SessionManager,
	(video, audio): (VideoStreamContext, AudioStreamContext),
) -> Result<(), BoxError> {
	tracing::info!("Launching session (compositor + app)...");
	session
		.launch_session()
		.await
		.map_err(|err| boxed_error(format!("Failed to launch session: {err}")))?;
	if let Some(delay) = args.test_pads {
		connect_test_pads(Duration::from_secs(delay));
	}
	let grant = session
		.authorize_stream(Ipv4Addr::LOCALHOST.into())
		.await
		.ok_or_else(|| boxed_error("Session has no stream authorization"))?;
	tracing::info!("Setting stream contexts...");
	session
		.set_stream_context(&grant, video, audio, false)
		.await
		.map_err(|err| boxed_error(format!("Failed to set stream context: {err}")))?;
	tracing::info!("Starting session streams...");
	session
		.start_session(&grant)
		.await
		.map_err(|err| boxed_error(format!("Failed to start session: {err}")))?;
	tracing::info!("Triggering video and audio pipelines...");
	session.trigger_streams_start().await;
	Ok(())
}

/// The pads live on a thread of their own, which removes them after a while.
fn connect_test_pads(delay: Duration) {
	let session_name = moonshine_core::session::pulse_runtime_subdir().to_string();
	std::thread::spawn(move || {
		std::thread::sleep(delay);
		let pads: Vec<_> = [false, true]
			.into_iter()
			.enumerate()
			.filter_map(|(index, playstation)| {
				moonshine_core::sandbox::TestGamepad::new(&session_name, index as u8, playstation)
					.map_err(|e| tracing::warn!("Failed to create a test pad: {e}"))
					.ok()
			})
			.collect();
		tracing::info!("Created {} test pads.", pads.len());
		std::thread::sleep(Duration::from_secs(6));
		drop(pads);
		tracing::info!("Removed the test pads.");
	});
}

/// Stream, and report on the frames after the warm-up.
async fn measure(
	args: &Args,
	workload: &Workload,
	format: NegotiatedVideoFormat,
	session: &SessionManager,
	mut stats: broadcast::Receiver<FrameStats>,
	contexts: (VideoStreamContext, AudioStreamContext),
) -> Result<BenchmarkReport, BoxError> {
	// Frames are measured from here; the arrival trace starts at the same time.
	let warmup_end = Instant::now() + Duration::from_secs(args.warmup);
	let client = Client::connect(args, warmup_end).await?;
	tracing::info!("Session active. Collecting stats...");
	let probe = args.runtime_probe.then(|| RuntimeProbe::start(warmup_end));
	let collected = collect(args, workload, session, &mut stats, warmup_end).await?;

	let end = ProcessSnapshot::take();
	let resources = serde_json::json!({
		"process": collected
			.measurement
			.as_ref()
			.map(|(start, _)| report::process_usage(start, &end)),
		"process_counts": report::process_counts(),
		"device_busy": collected.measurement.and_then(|(_, sampler)| sampler).map(DeviceBusySampler::finish),
	});
	let summary = if collected.total.count == 0 {
		tracing::warn!("No frames were encoded during the session.");
		None
	} else {
		collected.total.print_summary("Session")
	};
	let pacing = summary.as_ref().map(|summary| client.pacing(workload.fps, summary));
	let status = if collected.interrupted {
		"interrupted"
	} else if summary.is_some() {
		"ok"
	} else {
		"no_frames"
	};
	let record = serde_json::json!({
		"workload": workload.record(args, Some(format)),
		"status": status,
		"summary": summary.as_ref().map(report::summary),
		"pacing": pacing,
		"resources": resources,
		"stats_lagged": collected.lagged,
		"runtime_probe": probe.map_or(serde_json::Value::Null, RuntimeProbe::finish),
		"rate_updates": collected.rate_updates,
	});

	if args.detach_seconds > 0 && !collected.interrupted {
		let window = Duration::from_secs(args.detach_seconds);
		detach_measurement(session, &mut stats, &client.socket, contexts, window, args.vrr).await;
	}
	Ok(BenchmarkReport {
		summary,
		interrupted: collected.interrupted,
		record,
	})
}

/// A background task that ends with its owner.
struct TaskGuard(JoinHandle<()>);

impl Drop for TaskGuard {
	fn drop(&mut self) {
		self.0.abort();
	}
}

/// The stream's receiver. A live one: closing the discovery socket can
/// generate ICMP errors, and packetized bytes cannot establish actual UDP
/// submission.
struct Client {
	socket: Arc<UdpSocket>,
	arrivals: Arc<Mutex<ArrivalTrace>>,
	_task: TaskGuard,
}

impl Client {
	/// Send PING to the video socket so the packet handler learns the client
	/// address and actually transmits encoded frames over UDP (otherwise all
	/// packets are silently dropped waiting for a Moonlight client to connect).
	async fn connect(args: &Args, warmup_end: Instant) -> Result<Self, BoxError> {
		let trace = match &args.rtp_trace {
			Some(path) => {
				let mut trace = BufWriter::new(std::fs::File::create(path)?);
				writeln!(trace, "frame_index,rtp_timestamp,arrival_us")?;
				Some(trace)
			},
			None => None,
		};
		let socket = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
		socket.send_to(b"PING", VIDEO_ADDRESS).await?;
		let arrivals = Arc::new(Mutex::new(ArrivalTrace::default()));
		let task = tokio::spawn(receive(
			socket.clone(),
			arrivals.clone(),
			warmup_end,
			args.encrypt_video,
			trace,
		));
		Ok(Self {
			socket,
			arrivals,
			_task: TaskGuard(task),
		})
	}

	fn pacing(&self, fps: u32, summary: &StatsSummary) -> serde_json::Value {
		let pacing = report::pacing(
			&self.arrivals.lock().unwrap(),
			fps,
			Duration::from_secs_f64(summary.elapsed_s),
			summary.count,
		);
		let arrival = &pacing["arrival"];
		tracing::info!(
			"  pacing: expected={} delivered={} arrival interval p50={}us p95={}us p99={}us max={}us late={} missed slots={}",
			pacing["expected_frames"],
			pacing["delivered_frames"],
			arrival["interval_us"]["p50"],
			arrival["interval_us"]["p95"],
			arrival["interval_us"]["p99"],
			arrival["interval_us"]["max"],
			arrival["late_intervals"],
			arrival["missed_frame_slots"],
		);
		pacing
	}
}

/// Note when the first packet of each frame arrives.
async fn receive(
	socket: Arc<UdpSocket>,
	arrivals: Arc<Mutex<ArrivalTrace>>,
	warmup_end: Instant,
	encrypted: bool,
	mut trace: Option<BufWriter<std::fs::File>>,
) {
	let mut buffer = [0u8; 65536];
	let started = Instant::now();
	let mut last_frame = None;
	while let Ok((length, _)) = socket.recv_from(&mut buffer).await {
		let arrived = Instant::now();
		// Unencrypted shard: RTP header (timestamp at 4..8, big endian),
		// four bytes of padding, then NV_VIDEO_PACKET (frame index at 4..8).
		// Encrypted shard: iv(12), then the frame number in clear.
		if length < 24 {
			continue;
		}
		let frame_bytes = if encrypted { 12..16 } else { 20..24 };
		let frame = u32::from_le_bytes(buffer[frame_bytes].try_into().unwrap());
		if last_frame == Some(frame) {
			continue;
		}
		last_frame = Some(frame);
		if arrived >= warmup_end {
			arrivals.lock().unwrap().record(arrived);
		}
		if let Some(trace) = trace.as_mut()
			&& !encrypted
		{
			let rtp = u32::from_be_bytes(buffer[4..8].try_into().unwrap());
			let _ = writeln!(trace, "{frame},{rtp},{}", started.elapsed().as_micros());
		}
	}
}

/// `--runtime-probe`: how late the runtime's timers fire under this load.
struct RuntimeProbe {
	late_us: Arc<Mutex<Vec<u64>>>,
	_task: TaskGuard,
}

impl RuntimeProbe {
	fn start(warmup_end: Instant) -> Self {
		const INTERVAL: Duration = Duration::from_millis(1);
		let late_us = Arc::new(Mutex::new(Vec::new()));
		let samples = late_us.clone();
		let task = tokio::spawn(async move {
			loop {
				let started = Instant::now();
				tokio::time::sleep(INTERVAL).await;
				let late = started.elapsed().saturating_sub(INTERVAL);
				if Instant::now() >= warmup_end {
					samples.lock().unwrap().push(late.as_micros() as u64);
				}
			}
		});
		Self {
			late_us,
			_task: TaskGuard(task),
		}
	}

	fn finish(self) -> serde_json::Value {
		let mut samples = std::mem::take(&mut *self.late_us.lock().unwrap());
		samples.sort_unstable();
		let Some(&max) = samples.last() else {
			return serde_json::Value::Null;
		};
		let at = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
		tracing::info!(
			"Runtime probe: {} samples, timer lateness p50={}us p99={}us p99.9={}us max={max}us",
			samples.len(),
			at(0.5),
			at(0.99),
			at(0.999),
		);
		serde_json::json!({
			"samples": samples.len(),
			"lateness_us": { "p50": at(0.5), "p99": at(0.99), "p999": at(0.999), "max": max },
		})
	}
}

/// Frames of the measured part of a run.
struct Collected {
	total: StatsAccumulator,
	lagged: u64,
	/// Taken with the first measured frame.
	measurement: Option<(ProcessSnapshot, Option<DeviceBusySampler>)>,
	rate_updates: Vec<serde_json::Value>,
	interrupted: bool,
}

/// Collect frame statistics until the duration is over or the run is interrupted.
async fn collect(
	args: &Args,
	workload: &Workload,
	session: &SessionManager,
	stats_rx: &mut broadcast::Receiver<FrameStats>,
	warmup_end: Instant,
) -> Result<Collected, BoxError> {
	let mut collected = Collected {
		total: StatsAccumulator::new(),
		lagged: 0,
		measurement: None,
		rate_updates: Vec::new(),
		interrupted: false,
	};
	let mut interval = StatsAccumulator::new();
	let mut warned_no_frames = false;
	let started = tokio::time::Instant::now();
	let end = match workload.duration {
		0 => started + FOREVER,
		seconds => started + Duration::from_secs(seconds),
	};
	let mut rate_changes = args.rate_change.iter().copied().peekable();
	loop {
		let next_rate = rate_changes
			.peek()
			.map_or(FOREVER, |&(seconds, _)| Duration::from_secs(seconds));
		tokio::select! {
			biased;
			_ = tokio::time::sleep_until(started + next_rate) => {
				if let Some((seconds, rate)) = rate_changes.next() {
					let outcome = change_rate(session, rate).await?;
					tracing::info!(?outcome, "Live bitrate benchmark update");
					collected
						.rate_updates
						.push(serde_json::json!({"scheduled_s": seconds, "requested_bps": rate, "result": outcome}));
				}
			},
			_ = tokio::time::sleep_until(end) => {
				tracing::info!("Duration reached, stopping...");
				break;
			},
			result = stats_rx.recv() => match result {
				Ok(stats) if Instant::now() >= warmup_end => {
					if args.verbose {
						log_frame(&stats);
					}
					if collected.measurement.is_none() {
						collected.measurement = Some((ProcessSnapshot::take(), DeviceBusySampler::start()));
					}
					interval.add(&stats);
					collected.total.add(&stats);
					if interval.last_print.elapsed() >= Duration::from_secs(5) {
						interval = interval.print_and_reset_interval();
					}
				},
				Ok(_) => {},
				Err(broadcast::error::RecvError::Lagged(n)) => {
					tracing::warn!("Stats channel lagged, dropped {} frames", n);
					collected.lagged += n;
				},
				Err(broadcast::error::RecvError::Closed) => {
					tracing::info!("Stats channel closed (pipeline stopped).");
					break;
				},
			},
			_ = tokio::signal::ctrl_c() => {
				tracing::info!("Ctrl+C received, stopping...");
				collected.interrupted = true;
				break;
			},
			_ = tokio::time::sleep(Duration::from_secs(3)) => {
				if collected.total.count == 0 && Instant::now() >= warmup_end && !warned_no_frames {
					tracing::warn!("No frames received after 3s — check that the app renders to the compositor's Wayland/X11 display.");
					warned_no_frames = true;
				}
			},
		}
	}
	Ok(collected)
}

async fn change_rate(session: &SessionManager, rate: u32) -> Result<serde_json::Value, BoxError> {
	let reply = match session.bench_set_bitrate(rate).await {
		Ok(reply) => reply,
		Err(error) => return Ok(serde_json::json!({"state": "failed", "error": error})),
	};
	Ok(match tokio::time::timeout(Duration::from_secs(5), reply).await {
		Ok(Ok(update)) => serde_json::to_value(update)?,
		Ok(Err(_)) => serde_json::json!({"state": "failed", "error": "rate reply closed"}),
		Err(_) => serde_json::json!({"state": "pending", "status": session.bench_bitrate_status().await}),
	})
}

fn log_frame(stats: &FrameStats) {
	tracing::info!(
		"frame: total={}us ch_wait={}us import={}us convert={}us submit={}us queue={}us enc_wait={}us pkt={}us send={}us {} {}b",
		stats.total.as_micros(),
		stats.channel_wait.as_micros(),
		stats.import.as_micros(),
		stats.convert.as_micros(),
		stats.submit.as_micros(),
		stats.consumer_queue.as_micros(),
		stats.encode_wait.as_micros(),
		stats.packetize.as_micros(),
		stats.send.as_micros(),
		if stats.is_key_frame { "K" } else { "P" },
		stats.encoded_bytes,
	);
}
