use std::net::UdpSocket;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use clap::Parser;
use moonshine_core::ShutdownReason;
use moonshine_core::config::ApplicationConfig;
use moonshine_core::healthcheck::{self, Capabilities};
use moonshine_core::session::SessionContext;
use moonshine_core::session::SessionKeyData;
use moonshine_core::session::SessionKeys;
use moonshine_core::session::compositor::{BenchPointer, CaptureMode, CompositorConfig};
use moonshine_core::session::manager::{SessionManager, SessionManagerConfig};
use moonshine_core::session::stream::audio::AudioChannels;
use moonshine_core::session::stream::audio::AudioConfig;
use moonshine_core::session::stream::audio::AudioStreamConfig;
use moonshine_core::session::stream::audio::AudioStreamContext;
use moonshine_core::session::stream::control::ControlStreamConfig;
use moonshine_core::session::stream::video::VideoStreamConfig;
use moonshine_core::session::stream::video::VideoStreamContext;
use moonshine_core::session::stream::video::{BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat, VideoCodec};
use moonshine_core::session::stream::video::{ConversionQueueMode, EncoderPreference, FrameStats, PyroWaveQueueMode};
use moonshine_core::session::{RemoteInputKey, RemoteInputKeyId};
use tokio::signal;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser, Debug)]
#[command(name = "moonshine-bench", about = "Benchmark Moonshine's encoding pipeline")]
struct Args {
	/// Run the application with this profile (its own home folder in the sandbox).
	#[arg(long)]
	profile: Option<String>,
	/// Create an Xbox pad and a DualSense for the session this many seconds after the launch,
	/// and remove them 6 seconds later. Tests the sandbox's device task.
	#[arg(long)]
	test_pads: Option<u64>,
	/// Force composition to measure the fallback independently of fullscreen eligibility.
	#[arg(long)]
	composited: bool,
	/// Emulate client pointer use so the compositor cursor is visible: one
	/// motion (`static`) or motion on every refresh tick (`moving`).
	#[arg(long, value_parser = ["static", "moving"])]
	cursor: Option<String>,
	/// H.264/HEVC/AV1 conversion queue; auto prefers a dedicated compute family.
	#[arg(long, default_value = "auto", value_parser = ["auto", "graphics", "compute"])]
	conversion_queue: String,
	/// Frame callbacks per second while no client receives the stream
	/// (`compositor.detached_frame_rate`); 0 keeps the stream rate.
	#[arg(long, default_value_t = 0)]
	detached_frame_rate: u32,
	/// FEC threads per stream (`stream.video.fec_threads`); 0 scales with the host.
	#[arg(long, default_value_t = 0)]
	fec_threads: usize,
	/// H.264/HEVC/AV1 encoder backends (`stream.video.encoder`): auto prefers
	/// Vulkan Video and falls back to VA-API, then NVENC, per profile.
	#[arg(long, default_value = "auto", value_parser = ["auto", "vulkan", "vaapi", "nvenc"])]
	encoder: String,
	/// Application frame limit (`[frame_limit]`): off, stream, or a frame rate.
	#[arg(long, default_value = "off")]
	frame_limit: String,
	/// Limiter for `--frame-limit`.
	#[arg(long, default_value = "proton", value_parser = ["proton", "mangohud"])]
	frame_limit_method: String,
	/// PyroWave queue preference at normal priority; auto prefers graphics.
	#[arg(long, default_value = "auto", value_parser = ["auto", "graphics", "compute"])]
	pyrowave_queue: String,
	/// Use PyroWave's record-framed dialect as Nightjar does: SDR frames of an
	/// HDR stream are encoded as 10-bit sRGB SDR (BT.709 primaries and matrix).
	#[arg(long)]
	pyrowave_record: bool,
	/// Negotiate the extended PyroWave FEC block layout (up to 16 FEC blocks
	/// per frame) as Pyrolight does, instead of GameStream's four.
	#[arg(long)]
	pyrowave_fec_blocks_extended: bool,
	/// Transport measurement controls; encoding bitrate/quality remains unchanged.
	#[arg(long)]
	encrypt_video: bool,
	#[arg(long, default_value = "fixed", value_parser = ["off", "fixed", "auto"])]
	fec_mode: String,
	#[arg(long, default_value_t = 20)]
	fec_percentage: u8,
	#[arg(long, default_value_t = 2)]
	minimum_fec_packets: u32,
	#[arg(long, default_value_t = 1400)]
	packet_size: usize,

	/// Stream the running desktop (Desktop Mode, through the XDG Desktop
	/// Portal) instead of launching `command` in the isolated compositor. The
	/// resolution must match the captured output.
	#[arg(long)]
	desktop: bool,

	/// Command to run (application to spawn).
	command: Vec<String>,

	/// Run the built-in 4K/1440p/1080p x 60/120/360 FPS x HEVC/H.264/AV1 benchmark matrix.
	#[arg(long)]
	matrix: bool,

	/// Run a PyroWave-focused 1080p/1440p/4K x 60/120/144 FPS matrix.
	#[arg(long)]
	pyrowave_matrix: bool,

	/// Stream resolution (WxH).
	#[arg(long, default_value = "1920x1080")]
	resolution: String,

	/// Target FPS.
	#[arg(long, default_value_t = 60)]
	fps: u32,

	/// Target bitrate in bits per second.
	#[arg(long, default_value_t = 20_000_000)]
	bitrate: usize,

	/// Benchmark-only live conventional rate change, SECONDS:BITS_PER_SECOND;
	/// repeat in time order. Rates above the startup budget are clamped.
	#[arg(long, value_parser = parse_rate_change, conflicts_with_all = ["capabilities", "pyrowave_matrix", "cycles", "reconnect_cycles"])]
	rate_change: Vec<(u64, u32)>,

	/// Video codec.
	#[arg(long, default_value = "h264", value_parser = ["h264", "hevc", "av1", "pyrowave"])]
	codec: String,

	/// Chroma sampling mode.
	#[arg(long, default_value = "420", value_parser = ["420", "444"])]
	chroma: String,

	/// Scaler/encoder bit depth.
	#[arg(long, value_parser = parse_bit_depth)]
	bit_depth: Option<u8>,

	/// Encode full-range rather than limited-range YCbCr (PyroWave's default).
	#[arg(long, conflicts_with = "limited_range")]
	full_range: bool,

	/// Encode limited-range YCbCr, also for PyroWave (Moonlight clients' default).
	#[arg(long)]
	limited_range: bool,

	/// Seconds to run before stopping (0 = run until Ctrl+C).
	#[arg(long, default_value_t = 0)]
	duration: u64,

	/// Seconds to discard before recording stats (warmup period).
	#[arg(long, default_value_t = 4)]
	warmup: u64,

	/// Enable HDR mode.
	#[arg(long)]
	hdr: bool,

	/// Print per-frame stats to stderr instead of periodic summary.
	#[arg(long)]
	verbose: bool,

	/// Measure tokio runtime scheduling delay during the run with a 1 ms timer
	/// task on the session runtime (packetization and transport share it).
	#[arg(long)]
	runtime_probe: bool,

	/// After the measured run, compare N seconds attached with N seconds
	/// detached (both media epochs paused by a reconnecting client's ANNOUNCE,
	/// no PLAY), then PLAY again and report the time to the first frame.
	#[arg(long, default_value_t = 0)]
	detach_seconds: u64,

	/// Run N launch → stream → stop → relaunch sessions through one session
	/// manager, changing one negotiated setting per cycle.
	#[arg(long, default_value_t = 0)]
	cycles: u32,

	/// Run N authenticated resume → ANNOUNCE → PLAY reconnect epochs on one
	/// retained application, changing one negotiated setting per cycle.
	#[arg(long, default_value_t = 0)]
	reconnect_cycles: u32,

	/// Before the first `StartB` of `--reconnect-cycles`, reconnect twice (once
	/// unchanged, once with a new resolution) as a client that completed PLAY and
	/// disappeared would, then start. Each reconnect must finish within 10 s.
	#[arg(long)]
	reconnect_before_start: bool,

	/// Seconds of streaming verified in each cycle.
	#[arg(long, default_value_t = 2)]
	cycle_seconds: u64,

	/// Codec rotation for cycles; list only codecs the host encodes.
	#[arg(long, default_value = "h264,hevc,av1,pyrowave", value_parser = parse_codec_list)]
	cycle_codecs: String,

	/// Append one JSON object per cycle to this file.
	#[arg(long)]
	cycle_log: Option<std::path::PathBuf>,

	/// Act as a client that requested VRR presentation (`clientVrrRequested=1`),
	/// so the compositor uses presentation-driven capture.
	#[arg(long)]
	vrr: bool,

	/// Write one CSV row per received video frame (frame index, RTP timestamp,
	/// first-packet arrival in microseconds) to this file. Needs unencrypted video.
	#[arg(long)]
	rtp_trace: Option<std::path::PathBuf>,

	/// Write a machine-readable result document (schema `pyroshine-bench/1`)
	/// for the run or matrix to this file.
	#[arg(long)]
	json: Option<std::path::PathBuf>,

	/// Probe the capture GPU like the server does at startup, print its
	/// capabilities as JSON (also to `--json`) and exit.
	#[arg(long)]
	capabilities: bool,

	/// Probe capabilities first and record workloads the GPU cannot encode as
	/// `unsupported` instead of running them. A single unsupported run exits 3.
	#[arg(long)]
	skip_unsupported: bool,
}

#[path = "bench/cycles.rs"]
mod cycles;
#[path = "bench/report.rs"]
mod report;

/// Exit status of a single run the capture GPU cannot encode (`--skip-unsupported`).
const EXIT_UNSUPPORTED: i32 = 3;

/// Control-stream inactivity timeout. The benchmark has no Moonlight client to
/// send control pings, so the production timeout would end every run longer
/// than it (including `--duration 0` and long soak runs) after one minute.
const STREAM_TIMEOUT_SECS: u64 = 24 * 60 * 60;

fn parse_rate_change(value: &str) -> Result<(u64, u32), String> {
	let (time, rate) = value.split_once(':').ok_or("use SECONDS:BITS_PER_SECOND")?;
	let time = time.parse::<u64>().map_err(|_| "invalid rate-change time")?;
	if time > 86_400 {
		return Err("rate changes must be within 24 hours".into());
	}
	let rate = rate.parse::<u32>().map_err(|_| "invalid rate-change bitrate")?;
	if rate == 0 {
		return Err("rate-change bitrate must be non-zero".into());
	}
	Ok((time, rate))
}

fn parse_codec_list(value: &str) -> Result<String, String> {
	let valid = value
		.split(',')
		.map(str::trim)
		.all(|codec| matches!(codec, "h264" | "hevc" | "av1" | "pyrowave"));
	if valid && !value.trim().is_empty() {
		Ok(value.to_string())
	} else {
		Err("expected a comma-separated list of h264, hevc, av1 and pyrowave".to_string())
	}
}

fn parse_resolution(s: &str) -> Result<(u32, u32), String> {
	let parts: Vec<&str> = s.split('x').collect();
	if parts.len() != 2 {
		return Err("Invalid resolution format, expected WxH (e.g. 1920x1080)".to_string());
	}
	let w = parts[0].parse::<u32>().map_err(|e| format!("Invalid width: {}", e))?;
	let h = parts[1].parse::<u32>().map_err(|e| format!("Invalid height: {}", e))?;
	Ok((w, h))
}

fn parse_bit_depth(value: &str) -> Result<u8, String> {
	match value {
		"8" => Ok(8),
		"10" => Ok(10),
		_ => Err("bit depth must be 8 or 10".to_string()),
	}
}

fn bench_pointer(args: &Args) -> Option<BenchPointer> {
	args.cursor.as_deref().map(|mode| match mode {
		"static" => BenchPointer::Static,
		_ => BenchPointer::Moving,
	})
}

fn parse_codec(s: &str) -> VideoCodec {
	match s {
		"h264" => VideoCodec::H264,
		"hevc" => VideoCodec::Hevc,
		"av1" => VideoCodec::Av1,
		"pyrowave" => VideoCodec::PyroWave,
		_ => unreachable!(),
	}
}

fn selected_format(args: &Args, codec: VideoCodec) -> Result<NegotiatedVideoFormat, Box<dyn std::error::Error>> {
	let chroma = match args.chroma.as_str() {
		"420" => ChromaFormat::Yuv420,
		"444" => ChromaFormat::Yuv444,
		_ => unreachable!(),
	};
	let requested_depth = args.bit_depth.unwrap_or(if args.hdr { 10 } else { 8 });
	let bit_depth = match requested_depth {
		8 => BitDepth::Eight,
		10 => BitDepth::Ten,
		_ => unreachable!(),
	};
	let range = if args.full_range || (codec == VideoCodec::PyroWave && !args.limited_range) {
		ColorRange::Full
	} else {
		ColorRange::Limited
	};
	let mut format = if args.hdr {
		NegotiatedVideoFormat::hdr10(codec, chroma, range)
	} else {
		NegotiatedVideoFormat::sdr(codec, chroma, bit_depth, range)
	};
	// Preserve the command-line choice so contradictory HDR + 8-bit input is
	// reported rather than silently changed by the HDR10 constructor.
	format.bit_depth = bit_depth;
	format.validate().map_err(|reason| boxed_error(reason.to_string()))?;
	Ok(format)
}

fn percentiles(samples: &[u64]) -> (u64, u64, u64) {
	if samples.is_empty() {
		return (0, 0, 0);
	}

	fn percentile(sorted: &[u64], p: f64) -> u64 {
		let idx = ((sorted.len() as f64 * p).ceil() as usize)
			.saturating_sub(1)
			.min(sorted.len() - 1);
		sorted[idx]
	}

	let mut sorted = samples.to_vec();
	sorted.sort_unstable();
	(
		percentile(&sorted, 0.50),
		percentile(&sorted, 0.95),
		percentile(&sorted, 0.99),
	)
}

#[derive(Clone, Debug)]
struct LatencyDistribution {
	avg_us: f64,
	min_us: u64,
	max_us: u64,
	p50_us: u64,
	p95_us: u64,
	p99_us: u64,
}

impl LatencyDistribution {
	fn new(total_us: u128, samples: &[u64]) -> Self {
		if samples.is_empty() {
			return Self {
				avg_us: 0.0,
				min_us: 0,
				max_us: 0,
				p50_us: 0,
				p95_us: 0,
				p99_us: 0,
			};
		}

		let (p50_us, p95_us, p99_us) = percentiles(samples);
		let count = samples.len() as f64;
		Self {
			avg_us: total_us as f64 / count,
			min_us: samples.iter().copied().min().unwrap_or(0),
			max_us: samples.iter().copied().max().unwrap_or(0),
			p50_us,
			p95_us,
			p99_us,
		}
	}

	fn matrix_value(&self) -> String {
		format!(
			"{:.0}/{}/{}/{}/{}",
			self.avg_us, self.p50_us, self.p95_us, self.p99_us, self.max_us
		)
	}
}

#[derive(Clone, Debug)]
struct StatsSummary {
	count: u64,
	elapsed_s: f64,
	fps: f64,
	mbps: f64,
	wire_mbps: f64,
	encoded_size: SizeDistribution,
	avg_packets_per_frame: f64,
	stale_frames_dropped: u64,
	/// Parity as a percentage of data shards, and frames whose layout
	/// carried less parity than requested.
	effective_fec_percentage: f64,
	fec_reduced_frames: u64,
	total: LatencyDistribution,
	/// Content time (capture deadline or latch) to transport completion.
	age: LatencyDistribution,
	slot_wait: LatencyDistribution,
	/// Frames by outstanding count at submission (index 0 = 1 outstanding;
	/// the last bucket collects 4 or more).
	outstanding: [u64; 4],
	submit: LatencyDistribution,
	encode_wait: LatencyDistribution,
	avg_channel_wait_us: f64,
	avg_import_us: f64,
	avg_convert_us: f64,
	avg_consumer_queue_us: f64,
	avg_packetize_us: f64,
	avg_send_us: f64,
	avg_enqueue_us: f64,
	key_frames: u64,
	/// Content-time intervals of frames with new content (replays excluded).
	source_interval: LatencyDistribution,
	/// Frames by capture path: direct, direct with late layers, composited.
	capture_paths: [u64; 3],
	/// Composited frames by the first condition that ruled out direct export.
	composition_reasons: std::collections::BTreeMap<&'static str, u64>,
	vrr_frames: u64,
	attempted_packets: u64,
	submitted_packets: u64,
	failed_packets: u64,
	discarded_packets: u64,
}

#[derive(Clone, Debug)]
struct SizeDistribution {
	avg_bytes: f64,
	p50_bytes: u64,
	p95_bytes: u64,
	p99_bytes: u64,
	max_bytes: u64,
}

impl SizeDistribution {
	fn new(total: u64, samples: &[u64]) -> Self {
		if samples.is_empty() {
			return Self {
				avg_bytes: 0.0,
				p50_bytes: 0,
				p95_bytes: 0,
				p99_bytes: 0,
				max_bytes: 0,
			};
		}
		let (p50_bytes, p95_bytes, p99_bytes) = percentiles(samples);
		Self {
			avg_bytes: total as f64 / samples.len() as f64,
			p50_bytes,
			p95_bytes,
			p99_bytes,
			max_bytes: samples.iter().copied().max().unwrap_or(0),
		}
	}
}

impl StatsSummary {
	fn avg_accounted_us(&self) -> f64 {
		self.avg_channel_wait_us
			+ self.avg_import_us
			+ self.avg_convert_us
			+ self.submit.avg_us
			+ self.encode_wait.avg_us
			+ self.avg_packetize_us
			+ self.avg_send_us
			+ self.avg_enqueue_us
	}

	fn avg_delta_us(&self) -> f64 {
		self.total.avg_us - self.avg_accounted_us()
	}
}

struct BenchmarkReport {
	resolution_label: &'static str,
	resolution: String,
	target_fps: u32,
	codec: String,
	summary: Option<StatsSummary>,
	interrupted: bool,
	/// The `--json` record of this run.
	record: serde_json::Value,
}

struct MatrixReport {
	resolution_label: &'static str,
	resolution: String,
	target_fps: u32,
	codec: String,
	status: MatrixStatus,
}

enum MatrixStatus {
	Ok(Option<StatsSummary>),
	Failed(String),
	Interrupted(Option<StatsSummary>),
}

struct StatsAccumulator {
	count: u64,
	total_us: u128,
	channel_wait_us: u128,
	import_us: u128,
	convert_us: u128,
	submit_us: u128,
	consumer_queue_us: u128,
	encode_wait_us: u128,
	packetize_us: u128,
	send_us: u128,
	enqueue_us: u128,
	total_samples_us: Vec<u64>,
	age_us: u128,
	age_samples_us: Vec<u64>,
	slot_wait_us: u128,
	slot_wait_samples_us: Vec<u64>,
	outstanding: [u64; 4],
	submit_samples_us: Vec<u64>,
	encode_wait_samples_us: Vec<u64>,
	key_frames: u64,
	encoded_bytes: u64,
	wire_bytes: u64,
	packet_count: u64,
	encoded_size_samples: Vec<u64>,
	stale_frames_dropped: u64,
	data_shards: u64,
	parity_shards: u64,
	fec_reduced_frames: u64,
	source_interval_us: u128,
	source_interval_samples_us: Vec<u64>,
	capture_paths: [u64; 3],
	composition_reasons: std::collections::BTreeMap<&'static str, u64>,
	vrr_frames: u64,
	attempted_packets: u64,
	failed_packets: u64,
	discarded_packets: u64,
	start: Instant,
	last_print: Instant,
}

impl StatsAccumulator {
	fn new() -> Self {
		let now = Instant::now();
		Self {
			count: 0,
			total_us: 0,
			channel_wait_us: 0,
			import_us: 0,
			convert_us: 0,
			submit_us: 0,
			consumer_queue_us: 0,
			encode_wait_us: 0,
			packetize_us: 0,
			send_us: 0,
			enqueue_us: 0,
			total_samples_us: Vec::new(),
			age_us: 0,
			age_samples_us: Vec::new(),
			slot_wait_us: 0,
			slot_wait_samples_us: Vec::new(),
			outstanding: [0; 4],
			submit_samples_us: Vec::new(),
			encode_wait_samples_us: Vec::new(),
			key_frames: 0,
			encoded_bytes: 0,
			wire_bytes: 0,
			packet_count: 0,
			encoded_size_samples: Vec::new(),
			stale_frames_dropped: 0,
			data_shards: 0,
			parity_shards: 0,
			fec_reduced_frames: 0,
			source_interval_us: 0,
			source_interval_samples_us: Vec::new(),
			capture_paths: [0; 3],
			composition_reasons: std::collections::BTreeMap::new(),
			vrr_frames: 0,
			attempted_packets: 0,
			failed_packets: 0,
			discarded_packets: 0,
			start: now,
			last_print: now,
		}
	}

	fn add(&mut self, stats: &FrameStats) {
		if self.count == 0 {
			let now = Instant::now();
			self.start = now;
			self.last_print = now;
		}
		self.count += 1;
		let total = stats.total.as_micros() as u64;
		let submit = stats.submit.as_micros() as u64;
		let encode_wait = stats.encode_wait.as_micros() as u64;
		self.total_us += total as u128;
		self.channel_wait_us += stats.channel_wait.as_micros();
		self.import_us += stats.import.as_micros();
		self.convert_us += stats.convert.as_micros();
		self.submit_us += submit as u128;
		self.consumer_queue_us += stats.consumer_queue.as_micros();
		self.encode_wait_us += encode_wait as u128;
		self.packetize_us += stats.packetize.as_micros();
		self.send_us += stats.send.as_micros();
		self.enqueue_us += stats.enqueue.as_micros();
		self.total_samples_us.push(total);
		let age = (stats.total + stats.content_age).as_micros() as u64;
		self.age_us += age as u128;
		self.age_samples_us.push(age);
		let slot_wait = stats.slot_wait.as_micros() as u64;
		self.slot_wait_us += slot_wait as u128;
		self.slot_wait_samples_us.push(slot_wait);
		self.outstanding[(stats.outstanding as usize).clamp(1, 4) - 1] += 1;
		self.submit_samples_us.push(submit);
		self.encode_wait_samples_us.push(encode_wait);
		if stats.is_key_frame {
			self.key_frames += 1;
		}
		self.encoded_bytes += stats.encoded_bytes as u64;
		self.wire_bytes += stats.wire_bytes as u64;
		self.packet_count += stats.packet_count as u64;
		self.encoded_size_samples.push(stats.encoded_bytes as u64);
		self.stale_frames_dropped += u64::from(stats.stale_frames_dropped);
		self.data_shards += stats.data_shards as u64;
		self.parity_shards += stats.parity_shards as u64;
		self.fec_reduced_frames += u64::from(stats.fec_percentage < stats.requested_fec_percentage);
		if !stats.source_interval.is_zero() {
			let interval = stats.source_interval.as_micros() as u64;
			self.source_interval_us += interval as u128;
			self.source_interval_samples_us.push(interval);
		}
		self.capture_paths[match stats.capture_path() {
			"direct" => 0,
			"direct_late" => 1,
			_ => 2,
		}] += 1;
		if let Some(reason) = stats.composition_reason() {
			*self.composition_reasons.entry(reason).or_insert(0) += 1;
		}
		self.vrr_frames += u64::from(stats.vrr_capture);
		self.attempted_packets += stats.attempted_packet_count as u64;
		self.failed_packets += stats.failed_packet_count as u64;
		self.discarded_packets += stats.discarded_packet_count as u64;
	}

	fn summary(&self) -> Option<StatsSummary> {
		if self.count == 0 {
			return None;
		}
		let elapsed = self.start.elapsed().as_secs_f64();
		let fps = if elapsed > 0.0 {
			self.count as f64 / elapsed
		} else {
			0.0
		};
		let mbps = if elapsed > 0.0 {
			self.encoded_bytes as f64 * 8.0 / elapsed / 1_000_000.0
		} else {
			0.0
		};
		let wire_mbps = if elapsed > 0.0 {
			self.wire_bytes as f64 * 8.0 / elapsed / 1_000_000.0
		} else {
			0.0
		};

		Some(StatsSummary {
			count: self.count,
			elapsed_s: elapsed,
			fps,
			mbps,
			wire_mbps,
			encoded_size: SizeDistribution::new(self.encoded_bytes, &self.encoded_size_samples),
			avg_packets_per_frame: self.packet_count as f64 / self.count as f64,
			stale_frames_dropped: self.stale_frames_dropped,
			effective_fec_percentage: if self.data_shards == 0 {
				0.0
			} else {
				self.parity_shards as f64 * 100.0 / self.data_shards as f64
			},
			fec_reduced_frames: self.fec_reduced_frames,
			total: LatencyDistribution::new(self.total_us, &self.total_samples_us),
			age: LatencyDistribution::new(self.age_us, &self.age_samples_us),
			slot_wait: LatencyDistribution::new(self.slot_wait_us, &self.slot_wait_samples_us),
			outstanding: self.outstanding,
			submit: LatencyDistribution::new(self.submit_us, &self.submit_samples_us),
			encode_wait: LatencyDistribution::new(self.encode_wait_us, &self.encode_wait_samples_us),
			avg_channel_wait_us: self.channel_wait_us as f64 / self.count as f64,
			avg_import_us: self.import_us as f64 / self.count as f64,
			avg_convert_us: self.convert_us as f64 / self.count as f64,
			avg_consumer_queue_us: self.consumer_queue_us as f64 / self.count as f64,
			avg_packetize_us: self.packetize_us as f64 / self.count as f64,
			avg_send_us: self.send_us as f64 / self.count as f64,
			avg_enqueue_us: self.enqueue_us as f64 / self.count as f64,
			key_frames: self.key_frames,
			source_interval: LatencyDistribution::new(self.source_interval_us, &self.source_interval_samples_us),
			capture_paths: self.capture_paths,
			composition_reasons: self.composition_reasons.clone(),
			vrr_frames: self.vrr_frames,
			attempted_packets: self.attempted_packets,
			submitted_packets: self.packet_count,
			failed_packets: self.failed_packets,
			discarded_packets: self.discarded_packets,
		})
	}

	fn print_summary(&self, label: &str) -> Option<StatsSummary> {
		let summary = self.summary()?;

		tracing::info!(
			"{} [{} frames, {:.1} fps, {:.2} Mbps encoded, {:.2} Mbps submitted UDP payload]",
			label,
			summary.count,
			summary.fps,
			summary.mbps,
			summary.wire_mbps
		);
		tracing::info!(
			"  frame size: avg={:.0}B p50={}B p95={}B p99={}B max={}B packets/frame={:.1}",
			summary.encoded_size.avg_bytes,
			summary.encoded_size.p50_bytes,
			summary.encoded_size.p95_bytes,
			summary.encoded_size.p99_bytes,
			summary.encoded_size.max_bytes,
			summary.avg_packets_per_frame,
		);
		tracing::info!(
			"  total:    avg={avg_total:.0}us  min={}us  max={}us",
			summary.total.min_us,
			summary.total.max_us,
			avg_total = summary.total.avg_us
		);
		tracing::info!(
			"            p50={}us  p95={}us  p99={}us",
			summary.total.p50_us,
			summary.total.p95_us,
			summary.total.p99_us
		);
		tracing::info!(
			"  submit:   avg={avg_submit:.0}us  min={}us  max={}us",
			summary.submit.min_us,
			summary.submit.max_us,
			avg_submit = summary.submit.avg_us
		);
		tracing::info!(
			"            p50={}us  p95={}us  p99={}us",
			summary.submit.p50_us,
			summary.submit.p95_us,
			summary.submit.p99_us
		);
		tracing::info!(
			"  enc_wait: avg={avg_encode_wait:.0}us  min={}us  max={}us",
			summary.encode_wait.min_us,
			summary.encode_wait.max_us,
			avg_encode_wait = summary.encode_wait.avg_us
		);
		tracing::info!(
			"            p50={}us  p95={}us  p99={}us",
			summary.encode_wait.p50_us,
			summary.encode_wait.p95_us,
			summary.encode_wait.p99_us
		);
		tracing::info!(
			"  avg breakdown: ch_wait={avg_channel_wait:.0}us  import={avg_import:.0}us  convert={avg_convert:.0}us  submit={avg_submit:.0}us  enc_wait={avg_encode_wait:.0}us  pkt={avg_packetize:.0}us  enqueue={avg_enqueue:.0}us  send={avg_send:.0}us",
			avg_channel_wait = summary.avg_channel_wait_us,
			avg_import = summary.avg_import_us,
			avg_convert = summary.avg_convert_us,
			avg_submit = summary.submit.avg_us,
			avg_encode_wait = summary.encode_wait.avg_us,
			avg_packetize = summary.avg_packetize_us,
			avg_send = summary.avg_send_us,
			avg_enqueue = summary.avg_enqueue_us,
		);
		tracing::info!(
			"  accounted: avg={avg_accounted:.0}us  delta={avg_delta:.0}us  queue_diag={avg_consumer_queue:.0}us",
			avg_accounted = summary.avg_accounted_us(),
			avg_delta = summary.avg_delta_us(),
			avg_consumer_queue = summary.avg_consumer_queue_us
		);
		tracing::info!(
			"  frame age: avg={:.0}us p50={}us p95={}us p99={}us max={}us  slot_wait: avg={:.0}us p95={}us p99={}us  outstanding@submit 1/2/3/4+: {}/{}/{}/{}",
			summary.age.avg_us,
			summary.age.p50_us,
			summary.age.p95_us,
			summary.age.p99_us,
			summary.age.max_us,
			summary.slot_wait.avg_us,
			summary.slot_wait.p95_us,
			summary.slot_wait.p99_us,
			summary.outstanding[0],
			summary.outstanding[1],
			summary.outstanding[2],
			summary.outstanding[3],
		);
		tracing::info!("  key_frames: {}", summary.key_frames);
		tracing::info!("  stale compositor frames dropped: {}", summary.stale_frames_dropped);
		tracing::info!(
			"  fec: effective={:.1}% reduced frames={}",
			summary.effective_fec_percentage,
			summary.fec_reduced_frames
		);
		tracing::info!(
			"  capture: direct={} direct_late={} composited={} vrr={}  source interval: p50={}us p99={}us max={}us  packets failed/discarded: {}/{}",
			summary.capture_paths[0],
			summary.capture_paths[1],
			summary.capture_paths[2],
			summary.vrr_frames,
			summary.source_interval.p50_us,
			summary.source_interval.p99_us,
			summary.source_interval.max_us,
			summary.failed_packets,
			summary.discarded_packets,
		);

		Some(summary)
	}

	fn print_and_reset_interval(&mut self) -> Self {
		self.print_summary("Interval");
		Self::new()
	}
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
	// The sandbox's helper processes are this binary too (see `moonshine_core::sandbox`).
	moonshine_core::sandbox::run_helper_if_requested();
	tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()?
		.block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
	// Logs go to stderr, so stdout carries only results (`--capabilities` JSON).
	tracing_subscriber::registry()
		.with(
			tracing_subscriber::fmt::layer()
				.with_writer(std::io::stderr)
				.with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr())),
		)
		.with(EnvFilter::try_from_env("MOONSHINE_LOG").unwrap_or_else(|_| EnvFilter::new("info")))
		.init();

	let args = Args::parse();
	// A unit and PulseAudio socket of its own, so a benchmark does not stop the
	// session of a server on the same account (MOONSHINE_APPLICATION_UNIT
	// still overrides it).
	moonshine_core::session::use_default_application_unit("moonshine-bench.service");
	if args.rate_change.len() > 64 || args.rate_change.windows(2).any(|pair| pair[0].0 > pair[1].0) {
		return Err(boxed_error("at most 64 rate changes, ordered by time"));
	}
	if !args.rate_change.is_empty() && args.codec == "pyrowave" {
		return Err(boxed_error("live rates require a conventional codec"));
	}

	if args.capabilities {
		return run_capabilities(&args).await;
	}

	if args.command.is_empty() && !args.desktop {
		tracing::error!("No command provided. Usage: moonshine-bench [OPTIONS] <COMMAND>");
		std::process::exit(1);
	}

	if args.cycles > 0 {
		cycles::run_full_cycles(&args).await
	} else if args.reconnect_cycles > 0 {
		cycles::run_reconnect_cycles(&args).await
	} else if args.matrix || args.pyrowave_matrix {
		run_matrix(&args).await
	} else {
		run_single(&args).await
	}
}

fn encoder_preference(args: &Args) -> EncoderPreference {
	match args.encoder.as_str() {
		"vulkan" => EncoderPreference::Vulkan,
		"vaapi" => EncoderPreference::Vaapi,
		"nvenc" => EncoderPreference::Nvenc,
		_ => EncoderPreference::Auto,
	}
}

/// Probe the capture GPU exactly as the server does at startup. Blocking GPU
/// work, so it runs off the async runtime.
async fn probe_capabilities(args: &Args) -> Result<Capabilities, Box<dyn std::error::Error>> {
	let mut config = moonshine_core::config::Config::default();
	config.stream.video.encoder = encoder_preference(args);
	Ok(tokio::task::spawn_blocking(move || healthcheck::probe_capabilities(Some(&config))).await?)
}

async fn run_capabilities(args: &Args) -> Result<(), Box<dyn std::error::Error>> {
	let capabilities = probe_capabilities(args).await?;
	let document = report::document(Some(&capabilities), Vec::new(), unix_now());
	println!("{}", serde_json::to_string_pretty(&document)?);
	if let Some(path) = &args.json {
		report::write(path, &document)?;
	}
	Ok(())
}

/// Capabilities to gate workloads with, when `--skip-unsupported` asks for it.
async fn gating_capabilities(args: &Args) -> Result<Option<Capabilities>, Box<dyn std::error::Error>> {
	if !args.skip_unsupported {
		return Ok(None);
	}
	let capabilities = probe_capabilities(args).await?;
	tracing::info!(
		gpu = capabilities.gpu_name,
		profiles = ?healthcheck::codec_profile_labels(capabilities.supported_codecs),
		hdr = capabilities.hdr_supported,
		dma_buf = capabilities.dma_buf_supported,
		"Probed capture GPU capabilities"
	);
	Ok(Some(capabilities))
}

fn unix_now() -> u64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map(|elapsed| elapsed.as_secs())
		.unwrap_or(0)
}

fn write_json(args: &Args, capabilities: Option<&Capabilities>, runs: Vec<serde_json::Value>, started: u64) {
	if let Some(path) = &args.json {
		let document = report::document(capabilities, runs, started);
		match report::write(path, &document) {
			Ok(()) => tracing::info!(path = %path.display(), "Wrote benchmark results"),
			Err(err) => tracing::error!(path = %path.display(), %err, "Failed to write benchmark results"),
		}
	}
}

async fn run_single(args: &Args) -> Result<(), Box<dyn std::error::Error>> {
	let started = unix_now();
	let capabilities = gating_capabilities(args).await?;
	let result = run_benchmark(
		args,
		"",
		&args.resolution,
		args.fps,
		&args.codec,
		args.duration,
		capabilities.as_ref(),
	)
	.await;
	let record = match &result {
		Ok(report) => report.record.clone(),
		Err(err) => failed_record(args, &args.resolution, args.fps, &args.codec, args.duration, err),
	};
	let unsupported = record["status"] == "unsupported";
	let no_frames = record["status"] == "no_frames";
	write_json(args, capabilities.as_ref(), vec![record], started);
	result?;
	if unsupported {
		std::process::exit(EXIT_UNSUPPORTED);
	}
	if no_frames {
		return Err(boxed_error("No frames were encoded during the benchmark session"));
	}
	Ok(())
}

/// The requested workload, with the negotiated format once it is known.
fn workload(
	args: &Args,
	resolution: &str,
	target_fps: u32,
	codec: &str,
	duration: u64,
	format: Option<NegotiatedVideoFormat>,
) -> serde_json::Value {
	serde_json::json!({
		"codec": codec,
		"resolution": resolution,
		"fps": target_fps,
		"bitrate_bps": args.bitrate,
		"rate_changes": args.rate_change,
		"chroma": format.map(|format| format.chroma.to_string()).unwrap_or_else(|| args.chroma.clone()),
		"bit_depth": format.map(|format| format.bit_depth.bits()),
		"range": format.map(|format| format!("{:?}", format.range).to_lowercase()),
		"hdr": args.hdr,
		"encoder": if codec == "pyrowave" { "pyrowave".to_string() } else { args.encoder.clone() },
		"capture_mode": if args.composited { "composited" } else { "auto" },
		"vrr": args.vrr,
		"cursor": args.cursor,
		"encrypt_video": args.encrypt_video,
		"fec_mode": args.fec_mode,
		"fec_percentage": args.fec_percentage,
		"minimum_fec_packets": args.minimum_fec_packets,
		"packet_size": args.packet_size,
		"conversion_queue": args.conversion_queue,
		"fec_threads": args.fec_threads,
		"detached_frame_rate": args.detached_frame_rate,
		"pyrowave_queue": args.pyrowave_queue,
		"pyrowave_record": args.pyrowave_record,
		"pyrowave_fec_blocks_extended": args.pyrowave_fec_blocks_extended,
		"duration_s": duration,
		"warmup_s": args.warmup,
		"command": args.command,
	})
}

fn failed_record(
	args: &Args,
	resolution: &str,
	target_fps: u32,
	codec: &str,
	duration: u64,
	err: &dyn std::fmt::Display,
) -> serde_json::Value {
	serde_json::json!({
		"workload": workload(args, resolution, target_fps, codec, duration, None),
		"status": "failed",
		"error": err.to_string(),
	})
}

async fn run_matrix(args: &Args) -> Result<(), Box<dyn std::error::Error>> {
	const RESOLUTIONS: [(&str, &str); 3] = [("4k", "3840x2160"), ("1440p", "2560x1440"), ("1080p", "1920x1080")];
	const CONVENTIONAL_FPS_VALUES: [u32; 3] = [60, 120, 360];
	const PYROWAVE_FPS_VALUES: [u32; 3] = [60, 120, 144];
	const CONVENTIONAL_CODECS: [&str; 3] = ["hevc", "h264", "av1"];
	const PYROWAVE_CODECS: [&str; 1] = ["pyrowave"];
	let fps_values = if args.pyrowave_matrix {
		&PYROWAVE_FPS_VALUES
	} else {
		&CONVENTIONAL_FPS_VALUES
	};
	let codecs: &[&str] = if args.pyrowave_matrix {
		&PYROWAVE_CODECS
	} else {
		&CONVENTIONAL_CODECS
	};

	let duration = if args.duration == 0 {
		tracing::info!("Matrix mode requires a finite duration; defaulting to 8s. Pass --duration to override.");
		8
	} else {
		args.duration
	};

	let started = unix_now();
	let capabilities = gating_capabilities(args).await?;
	let mut reports = Vec::new();
	let mut records = Vec::new();
	let mut interrupted = false;

	tracing::info!("Starting Moonshine benchmark matrix");
	tracing::info!("  command:    {}", args.command.join(" "));
	tracing::info!("  duration:   {}s", duration);
	tracing::info!("  warmup:     {}s", args.warmup);
	tracing::info!("  fps:        {:?}", fps_values);
	tracing::info!("  bitrate:    {} bps", args.bitrate);
	tracing::info!("  hdr:        {}", args.hdr);

	'outer: for (resolution_label, resolution) in RESOLUTIONS {
		for &fps in fps_values {
			for &codec in codecs {
				tracing::info!(
					"Starting matrix run: {} {} {}fps {}",
					resolution_label,
					resolution,
					fps,
					codec
				);

				match run_benchmark(
					args,
					resolution_label,
					resolution,
					fps,
					codec,
					duration,
					capabilities.as_ref(),
				)
				.await
				{
					Ok(report) => {
						let no_frames = report.record["status"] == "no_frames";
						records.push(report.record);
						interrupted = report.interrupted;
						let status = if report.interrupted {
							MatrixStatus::Interrupted(report.summary)
						} else if no_frames {
							MatrixStatus::Failed("no frames were encoded".to_string())
						} else {
							MatrixStatus::Ok(report.summary)
						};
						reports.push(MatrixReport {
							resolution_label: report.resolution_label,
							resolution: report.resolution,
							target_fps: report.target_fps,
							codec: report.codec,
							status,
						});

						if interrupted {
							break 'outer;
						}
					},
					Err(err) => {
						records.push(failed_record(args, resolution, fps, codec, duration, &err));
						tracing::error!(
							"Matrix run failed: {} {} {}fps {}: {}",
							resolution_label,
							resolution,
							fps,
							codec,
							err
						);
						reports.push(MatrixReport {
							resolution_label,
							resolution: resolution.to_string(),
							target_fps: fps,
							codec: codec.to_string(),
							status: MatrixStatus::Failed(err.to_string()),
						});
					},
				}
			}
		}
	}

	print_matrix_summary(&reports);
	write_json(args, capabilities.as_ref(), records, started);

	if interrupted {
		return Err(boxed_error("Matrix benchmark interrupted"));
	}

	let failures = reports
		.iter()
		.filter(|report| matches!(report.status, MatrixStatus::Failed(_)))
		.count();
	if failures > 0 {
		return Err(boxed_error(format!("{failures} matrix benchmark run(s) failed")));
	}

	Ok(())
}

async fn run_benchmark(
	args: &Args,
	resolution_label: &'static str,
	resolution: &str,
	target_fps: u32,
	codec: &str,
	duration: u64,
	capabilities: Option<&Capabilities>,
) -> Result<BenchmarkReport, Box<dyn std::error::Error>> {
	let (width, height) = parse_resolution(resolution).map_err(boxed_error)?;
	let video_format = parse_codec(codec);
	let negotiated_format = selected_format(args, video_format)?;
	let workload = workload(args, resolution, target_fps, codec, duration, Some(negotiated_format));
	if let Some(reason) =
		capabilities.and_then(|capabilities| report::unsupported_reason(capabilities, negotiated_format))
	{
		tracing::warn!(resolution, target_fps, codec, reason, "Skipping unsupported workload");
		return Ok(BenchmarkReport {
			resolution_label,
			resolution: resolution.to_string(),
			target_fps,
			codec: codec.to_string(),
			summary: None,
			interrupted: false,
			record: serde_json::json!({ "workload": workload, "status": "unsupported", "reason": reason }),
		});
	}

	tracing::info!("Starting Moonshine benchmark");
	tracing::info!("  command:    {}", args.command.join(" "));
	tracing::info!("  resolution: {}x{}", width, height);
	tracing::info!("  fps:        {}", target_fps);
	tracing::info!("  bitrate:    {} bps", args.bitrate);
	tracing::info!("  codec:      {}", codec);
	tracing::info!("  chroma:     {}", negotiated_format.chroma);
	tracing::info!("  bit depth:  {}", negotiated_format.bit_depth.bits());
	tracing::info!("  range:      {:?}", negotiated_format.range);
	tracing::info!("  hdr:        {}", args.hdr);
	let duration_str = if duration == 0 {
		"infinite".to_string()
	} else {
		duration.to_string()
	};
	tracing::info!("  duration:   {}s", duration_str);
	tracing::info!("  warmup:     {}s", args.warmup);

	let shutdown = ShutdownManager::<ShutdownReason>::new();
	let session_manager = SessionManager::new(
		SessionManagerConfig {
			compositor: CompositorConfig {
				capture_mode: if args.composited {
					CaptureMode::Composited
				} else {
					CaptureMode::Auto
				},
				bench_pointer: bench_pointer(args),
				detached_frame_rate: args.detached_frame_rate,
				..Default::default()
			},
			video: VideoStreamConfig {
				fec_percentage: args.fec_percentage,
				fec_mode: match args.fec_mode.as_str() {
					"off" => moonshine_core::session::stream::video::FecMode::Off,
					"auto" => moonshine_core::session::stream::video::FecMode::Auto,
					_ => moonshine_core::session::stream::video::FecMode::Fixed,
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
				..VideoStreamConfig::default()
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
			address: "127.0.0.1".to_string(),
			stream_timeout: Duration::from_secs(STREAM_TIMEOUT_SECS),
			inhibit_sleep: false,
			frame_limit: frame_limit(args)?,
			// The probed backend per profile, as the server uses it.
			encoder_table: capabilities
				.map(|capabilities| capabilities.gpu.encoder_table())
				.unwrap_or_default(),
			..Default::default()
		},
		shutdown.clone(),
	)
	.map_err(|_| boxed_error("Failed to create session manager"))?;

	let mut stats_rx = session_manager.bench_stats_receiver();

	let app_config = ApplicationConfig {
		title: "bench".to_string(),
		mode: if args.desktop {
			moonshine_core::config::SessionMode::Desktop
		} else {
			moonshine_core::config::SessionMode::Game
		},
		command: args.command.clone(),
		profile: args.profile.clone(),
		..Default::default()
	};

	let session_ctx = SessionContext {
		application: app_config,
		application_id: 1,
		launch_metadata: Default::default(),
		resolution: (width, height),
		refresh_rate: target_fps,
		keys: SessionKeys::Keys(SessionKeyData::new(
			RemoteInputKey::from_bytes([0; 16]),
			RemoteInputKeyId::new(0),
		)),
		audio_channels: AudioChannels::Stereo,
		audio_channel_mask: 0x3,
		hdr: args.hdr,
		hdr_mode: None,
		// The benchmark is the local client: it discovers the video endpoint
		// with a legacy PING from loopback below.
		client_ip: std::net::Ipv4Addr::LOCALHOST.into(),
		client_identity: None,
		vrr_requested: args.vrr,
		browser: None,
	};

	tracing::info!("Initializing session...");
	session_manager
		.initialize_session(session_ctx)
		.await
		.map_err(|_| boxed_error("Failed to initialize session"))?;

	tracing::info!("Launching session (compositor + app)...");
	if let Err(err) = session_manager.launch_session().await {
		let _ = session_manager.stop_session().await;
		return Err(boxed_error(format!("Failed to launch session: {err:?}")));
	}

	if let Some(delay) = args.test_pads {
		// The pads live on a thread of their own, which removes them after a while.
		let session_name = moonshine_core::session::pulse_runtime_subdir().to_string();
		std::thread::spawn(move || {
			std::thread::sleep(Duration::from_secs(delay));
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

	let video_ctx = VideoStreamContext {
		pyrowave_dialect: (negotiated_format.codec == VideoCodec::PyroWave).then_some(if args.pyrowave_record {
			moonshine_core::session::stream::video::pyrowave_protocol::PyroWaveDialect::RecordFramed
		} else {
			moonshine_core::session::stream::video::pyrowave_protocol::PyroWaveDialect::NativeWireV1
		}),
		// `--pyrowave-record` emulates Nightjar, which presents by HDR mode.
		pyrowave_sdr_as_sdr: args.pyrowave_record,
		fec_layout: if args.pyrowave_fec_blocks_extended && negotiated_format.codec == VideoCodec::PyroWave {
			moonshine_core::session::stream::video::pyrowave_protocol::FecBlockLayout::Extended
		} else {
			moonshine_core::session::stream::video::pyrowave_protocol::FecBlockLayout::GameStream
		},
		width,
		height,
		fps: target_fps,
		packet_size: args.packet_size,
		bitrate: args.bitrate,
		minimum_fec_packets: args.minimum_fec_packets,
		qos: false,
		format: negotiated_format,
		max_reference_frames: 1,
		encrypt_video: args.encrypt_video,
		// The bench sends over loopback, which has no physical link to bound.
		link_mbps: 0,
		client_link_mbps: 0,
		pacing_link_mbps: 0,
	};

	let audio_ctx = AudioStreamContext {
		// Negotiation accepts only the 5/10 ms durations the mixer implements;
		// 5 ms is what Moonlight requests (and what 20 previously fell back to).
		packet_duration_ms: 5,
		qos: false,
		audio_config: AudioConfig::default(),
		encrypt_audio: false,
	};

	let Some(grant) = session_manager
		.authorize_stream(std::net::Ipv4Addr::LOCALHOST.into())
		.await
	else {
		let _ = session_manager.stop_session().await;
		return Err(boxed_error("Session has no stream authorization"));
	};

	let (video_ctx_for_detach, audio_ctx_for_detach) = (video_ctx.clone(), audio_ctx.clone());
	tracing::info!("Setting stream contexts...");
	if let Err(err) = session_manager
		.set_stream_context(&grant, video_ctx, audio_ctx, false)
		.await
	{
		let _ = session_manager.stop_session().await;
		return Err(boxed_error(format!("Failed to set stream context: {err:?}")));
	}

	tracing::info!("Starting session streams...");
	if let Err(err) = session_manager.start_session(&grant).await {
		let _ = session_manager.stop_session().await;
		return Err(boxed_error(format!("Failed to start session: {err:?}")));
	}

	tracing::info!("Triggering video and audio pipelines...");
	session_manager.trigger_streams_start().await;

	// Send PING to the video socket so the packet handler learns the client
	// address and actually transmits encoded frames over UDP (otherwise all
	// packets are silently dropped waiting for a Moonlight client to connect).
	let ping_addr: std::net::SocketAddr = "127.0.0.1:47998".parse().unwrap();
	// Keep a live receiver: closing the discovery socket can generate ICMP
	// errors, and packetized bytes cannot establish actual UDP submission.
	struct DrainGuard(tokio::task::JoinHandle<()>);
	impl Drop for DrainGuard {
		fn drop(&mut self) {
			self.0.abort();
		}
	}
	// Frames are measured from here; the arrival trace starts at the same time.
	let warmup_deadline = Instant::now() + Duration::from_secs(args.warmup);
	let arrivals = std::sync::Arc::new(std::sync::Mutex::new(report::ArrivalTrace::default()));
	let ping_sock = UdpSocket::bind("127.0.0.1:0")?;
	ping_sock.send_to(b"PING", ping_addr)?;
	ping_sock.set_nonblocking(true)?;
	let receiver = std::sync::Arc::new(tokio::net::UdpSocket::from_std(ping_sock)?);
	let mut rtp_trace = match &args.rtp_trace {
		Some(path) => Some(std::io::BufWriter::new(std::fs::File::create(path)?)),
		None => None,
	};
	if let Some(trace) = rtp_trace.as_mut() {
		use std::io::Write;
		writeln!(trace, "frame_index,rtp_timestamp,arrival_us")?;
	}
	let encrypted = args.encrypt_video;
	let _udp_receiver = DrainGuard(tokio::spawn({
		let receiver = receiver.clone();
		let arrivals = arrivals.clone();
		async move {
			let mut buffer = [0u8; 65536];
			let started = Instant::now();
			let mut last_frame = None;
			while let Ok((length, _)) = receiver.recv_from(&mut buffer).await {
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
				if arrived >= warmup_deadline {
					arrivals.lock().unwrap().record(arrived);
				}
				if let Some(trace) = rtp_trace.as_mut()
					&& !encrypted
				{
					let rtp = u32::from_be_bytes(buffer[4..8].try_into().unwrap());
					use std::io::Write;
					let _ = writeln!(trace, "{frame},{rtp},{}", started.elapsed().as_micros());
				}
			}
			if let Some(mut trace) = rtp_trace {
				use std::io::Write;
				let _ = trace.flush();
			}
		}
	}));
	let detach_contexts = (video_ctx_for_detach, audio_ctx_for_detach);

	tracing::info!("Session active. Collecting stats...");
	let probe = args.runtime_probe.then(|| {
		let samples = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
		let task = tokio::spawn({
			let samples = samples.clone();
			let warmup = Instant::now() + Duration::from_secs(args.warmup);
			async move {
				loop {
					let started = Instant::now();
					tokio::time::sleep(Duration::from_millis(1)).await;
					let late = started.elapsed().saturating_sub(Duration::from_millis(1));
					if Instant::now() >= warmup {
						samples.lock().unwrap().push(late.as_micros() as u64);
					}
				}
			}
		});
		(samples, DrainGuard(task))
	});

	let mut accum = StatsAccumulator::new();
	let mut total = StatsAccumulator::new();
	let mut warned_no_frames = false;
	let mut stats_lagged = 0u64;
	let mut measurement_start: Option<(report::ProcessSnapshot, Option<report::DeviceBusySampler>)> = None;

	let duration_deadline = if duration > 0 {
		Some(Instant::now() + Duration::from_secs(duration))
	} else {
		None
	};
	let mut interrupted = false;
	let rate_started = tokio::time::Instant::now();
	let mut rate_changes = args.rate_change.iter().copied().peekable();
	let mut rate_results = Vec::new();

	loop {
		let duration_remaining = duration_deadline
			.map(|d| d.saturating_duration_since(Instant::now()))
			.unwrap_or(Duration::from_secs(86400 * 365 * 100)); // ~100 years = no limit
		tokio::select! {
			biased;
			_ = tokio::time::sleep_until(rate_started + Duration::from_secs(rate_changes.peek().map_or(86400 * 365, |(seconds, _)| *seconds))), if rate_changes.peek().is_some() => {
				let (seconds, rate) = rate_changes.next().unwrap();
				let outcome = match session_manager.bench_set_bitrate(rate).await {
					Ok(reply) => match tokio::time::timeout(Duration::from_secs(5), reply).await {
						Ok(Ok(update)) => serde_json::to_value(update)?,
						Ok(Err(_)) => serde_json::json!({"state": "failed", "error": "rate reply closed"}),
						Err(_) => serde_json::json!({"state": "pending", "status": session_manager.bench_bitrate_status().await}),
					},
					Err(error) => serde_json::json!({"state": "failed", "error": error}),
				};
				tracing::info!(?outcome, "Live bitrate benchmark update");
				rate_results.push(serde_json::json!({"scheduled_s": seconds, "requested_bps": rate, "result": outcome}));
			},
			result = stats_rx.recv() => {
				match result {
					Ok(stats) => {
						if Instant::now() >= warmup_deadline {
							if args.verbose {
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
							if measurement_start.is_none() {
								measurement_start = Some((report::ProcessSnapshot::take(), report::DeviceBusySampler::start()));
							}
							accum.add(&stats);
							total.add(&stats);

							if accum.last_print.elapsed() >= Duration::from_secs(5) {
								accum = accum.print_and_reset_interval();
							}

							if duration_deadline.is_some_and(|d| Instant::now() >= d) {
								tracing::info!("Duration reached, stopping...");
								break;
							}
						}
					},
					Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
						tracing::warn!("Stats channel lagged, dropped {} frames", n);
						stats_lagged += n;
					},
					Err(tokio::sync::broadcast::error::RecvError::Closed) => {
						tracing::info!("Stats channel closed (pipeline stopped).");
						break;
					},
				}
			},
			_ = signal::ctrl_c() => {
				tracing::info!("Ctrl+C received, stopping...");
				interrupted = true;
				break;
			},
			_ = tokio::time::sleep(duration_remaining) => {
				if duration_deadline.is_some_and(|d| Instant::now() >= d) {
					tracing::info!("Duration reached, stopping...");
					break;
				}
			},
			_ = tokio::time::sleep(Duration::from_secs(3)) => {
				if total.count == 0 && Instant::now() >= warmup_deadline && !warned_no_frames {
					tracing::warn!("No frames received after 3s — check that the app renders to the compositor's Wayland/X11 display.");
					warned_no_frames = true;
				}
			},
		}
	}

	let measurement_end = report::ProcessSnapshot::take();
	let resources = serde_json::json!({
		"process": measurement_start
			.as_ref()
			.map(|(start, _)| report::process_usage(start, &measurement_end)),
		"process_counts": report::process_counts(),
		"device_busy": measurement_start.and_then(|(_, sampler)| sampler).map(report::DeviceBusySampler::finish),
	});
	let summary = if total.count == 0 {
		tracing::warn!("No frames were encoded during the session.");
		None
	} else {
		total.print_summary("Session")
	};
	let pacing = summary.as_ref().map(|summary| {
		let arrivals = arrivals.lock().unwrap();
		let pacing = report::pacing(
			&arrivals,
			target_fps,
			Duration::from_secs_f64(summary.elapsed_s),
			summary.count,
		);
		tracing::info!(
			"  pacing: expected={} delivered={} arrival interval p50={}us p95={}us p99={}us max={}us late={} missed slots={}",
			pacing["expected_frames"],
			pacing["delivered_frames"],
			pacing["arrival"]["interval_us"]["p50"],
			pacing["arrival"]["interval_us"]["p95"],
			pacing["arrival"]["interval_us"]["p99"],
			pacing["arrival"]["interval_us"]["max"],
			pacing["arrival"]["late_intervals"],
			pacing["arrival"]["missed_frame_slots"],
		);
		pacing
	});
	let mut runtime_probe = serde_json::Value::Null;
	if let Some((samples, _task)) = probe {
		let mut samples = samples.lock().unwrap().clone();
		samples.sort_unstable();
		if !samples.is_empty() {
			let at = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
			tracing::info!(
				"Runtime probe: {} samples, timer lateness p50={}us p99={}us p99.9={}us max={}us",
				samples.len(),
				at(0.5),
				at(0.99),
				at(0.999),
				samples[samples.len() - 1]
			);
			runtime_probe = serde_json::json!({
				"samples": samples.len(),
				"lateness_us": { "p50": at(0.5), "p99": at(0.99), "p999": at(0.999), "max": samples[samples.len() - 1] },
			});
		}
	}
	let record = serde_json::json!({
		"workload": workload,
		"status": if interrupted { "interrupted" } else if summary.is_some() { "ok" } else { "no_frames" },
		"summary": summary.as_ref().map(report::summary),
		"pacing": pacing,
		"resources": resources,
		"stats_lagged": stats_lagged,
		"runtime_probe": runtime_probe,
		"rate_updates": rate_results,
	});

	if args.detach_seconds > 0 && !interrupted {
		detach_measurement(
			&session_manager,
			&mut stats_rx,
			&receiver,
			ping_addr,
			detach_contexts,
			Duration::from_secs(args.detach_seconds),
			args.vrr,
		)
		.await;
	}

	tracing::info!("Stopping session...");
	let _ = session_manager.stop_session().await;

	tracing::info!("Done.");
	Ok(BenchmarkReport {
		resolution_label,
		resolution: format!("{}x{}", width, height),
		target_fps,
		codec: codec.to_string(),
		summary,
		interrupted,
		record,
	})
}

/// CPU seconds used by this process and busy nanoseconds per DRM engine of
/// its own GPU clients (`/proc/self/fdinfo`, deduplicated by client id). The
/// application runs in its own unit and is not included.
fn process_usage() -> (f64, std::collections::BTreeMap<String, u64>) {
	let cpu = std::fs::read_to_string("/proc/self/stat")
		.ok()
		.and_then(|stat| {
			// Fields after the parenthesized command; utime and stime are 14 and 15.
			let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
			let ticks = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
			// USER_HZ is 100 on Linux.
			Some(ticks as f64 / 100.0)
		})
		.unwrap_or(0.0);
	let mut clients = std::collections::BTreeMap::<String, std::collections::BTreeMap<String, u64>>::new();
	if let Ok(entries) = std::fs::read_dir("/proc/self/fdinfo") {
		for entry in entries.flatten() {
			let Ok(info) = std::fs::read_to_string(entry.path()) else {
				continue;
			};
			let mut client = None;
			let mut engines = std::collections::BTreeMap::new();
			for line in info.lines() {
				if let Some(id) = line.strip_prefix("drm-client-id:") {
					client = Some(id.trim().to_string());
				} else if let Some(rest) = line.strip_prefix("drm-engine-")
					&& let Some((engine, value)) = rest.split_once(':')
					&& let Some(ns) = value.trim().strip_suffix(" ns").and_then(|ns| ns.trim().parse().ok())
				{
					engines.insert(engine.to_string(), ns);
				}
			}
			if let Some(client) = client {
				clients.insert(client, engines);
			}
		}
	}
	let mut engines = std::collections::BTreeMap::new();
	for client in clients.into_values() {
		for (engine, ns) in client {
			*engines.entry(engine).or_insert(0) += ns;
		}
	}
	(cpu, engines)
}

/// Frames and resources used during `window`.
struct Window {
	frames: u64,
	cpu_percent: f64,
	gpu_ms_per_s: std::collections::BTreeMap<String, f64>,
}

async fn measure_window(stats_rx: &mut tokio::sync::broadcast::Receiver<FrameStats>, window: Duration) -> Window {
	let (cpu_before, gpu_before) = process_usage();
	let started = Instant::now();
	let mut frames = 0;
	let _ = tokio::time::timeout(window, async {
		loop {
			match stats_rx.recv().await {
				Ok(_) => frames += 1,
				Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => frames += n,
				Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
			}
		}
	})
	.await;
	let elapsed = started.elapsed().as_secs_f64();
	let (cpu_after, gpu_after) = process_usage();
	Window {
		frames,
		cpu_percent: (cpu_after - cpu_before) / elapsed * 100.0,
		gpu_ms_per_s: gpu_after
			.into_iter()
			.map(|(engine, ns)| {
				let before = gpu_before.get(&engine).copied().unwrap_or(0);
				(engine, ns.saturating_sub(before) as f64 / 1e6 / elapsed)
			})
			.collect(),
	}
}

/// Compare an attached window with a detached one (review 2026-10-05
/// PERF-001): after a reconnecting client's ANNOUNCE pauses both media epochs
/// and before its PLAY, no media should be produced. Then PLAY and time the
/// first frame of the resumed epoch.
async fn detach_measurement(
	session_manager: &SessionManager,
	stats_rx: &mut tokio::sync::broadcast::Receiver<FrameStats>,
	receiver: &tokio::net::UdpSocket,
	ping_addr: std::net::SocketAddr,
	(video_ctx, audio_ctx): (VideoStreamContext, AudioStreamContext),
	window: Duration,
	vrr_requested: bool,
) {
	let attached = measure_window(stats_rx, window).await;
	let detached = async {
		session_manager
			.bench_resume(
				SessionKeyData::new(RemoteInputKey::from_bytes([1; 16]), RemoteInputKeyId::new(1)),
				std::net::Ipv4Addr::LOCALHOST.into(),
				vrr_requested,
			)
			.await
			.ok()?;
		let grant = session_manager
			.authorize_stream(std::net::Ipv4Addr::LOCALHOST.into())
			.await?;
		session_manager
			.set_stream_context(&grant, video_ctx, audio_ctx, false)
			.await
			.ok()?;
		// Let in-flight work drain before measuring.
		tokio::time::sleep(Duration::from_millis(500)).await;
		while stats_rx.try_recv().is_ok() {}
		let detached = measure_window(stats_rx, window).await;
		let resumed = Instant::now();
		session_manager.start_session(&grant).await.ok()?;
		let _ = receiver.send_to(b"PING", ping_addr).await;
		let first = tokio::time::timeout(Duration::from_secs(5), stats_rx.recv()).await;
		let first_frame = match first {
			Ok(Ok(stats)) => Some((resumed.elapsed(), stats.is_key_frame)),
			_ => None,
		};
		Some((detached, first_frame))
	}
	.await;
	let Some((detached, first_frame)) = detached else {
		tracing::error!("Detach measurement failed to pause or resume the session");
		return;
	};
	for (label, w) in [("attached", &attached), ("detached", &detached)] {
		tracing::info!(
			"Detach measurement {label}: {} frames in {}s, process CPU {:.1}%, GPU ms/s {:?}",
			w.frames,
			window.as_secs(),
			w.cpu_percent,
			w.gpu_ms_per_s
				.iter()
				.map(|(engine, ms)| format!("{engine}={ms:.2}"))
				.collect::<Vec<_>>()
		);
	}
	match first_frame {
		Some((latency, key)) => tracing::info!(
			"Detach measurement resume: first frame after {:.1} ms (key frame: {key})",
			latency.as_secs_f64() * 1000.0
		),
		None => tracing::error!("Detach measurement resume: no frame within 5 s"),
	}
}

fn print_matrix_summary(reports: &[MatrixReport]) {
	tracing::info!("Moonshine benchmark matrix summary");
	tracing::info!("Latency distributions (us): values are avg/p50/p95/p99/max");
	tracing::info!(
		"  {:<8} {:<10} {:>6} {:<5} {:<11} {:>7} {:>7} {:>8}  {:>24}  {:>24}  {:>24}",
		"label",
		"resolution",
		"target",
		"codec",
		"status",
		"frames",
		"actual",
		"mbps",
		"total",
		"submit",
		"enc_wait"
	);

	for report in reports {
		match &report.status {
			MatrixStatus::Ok(Some(summary)) | MatrixStatus::Interrupted(Some(summary)) => {
				let status = if matches!(&report.status, MatrixStatus::Ok(_)) {
					"ok"
				} else {
					"interrupted"
				};
				tracing::info!(
					"  {:<8} {:<10} {:>6} {:<5} {:<11} {:>7} {:>7.1} {:>8.2}  {:>24}  {:>24}  {:>24}",
					report.resolution_label,
					report.resolution,
					report.target_fps,
					report.codec,
					status,
					summary.count,
					summary.fps,
					summary.mbps,
					summary.total.matrix_value(),
					summary.submit.matrix_value(),
					summary.encode_wait.matrix_value(),
				);
			},
			MatrixStatus::Ok(None) | MatrixStatus::Interrupted(None) => {
				let status = if matches!(&report.status, MatrixStatus::Ok(_)) {
					"no-frames"
				} else {
					"interrupted"
				};
				tracing::info!(
					"  {:<8} {:<10} {:>6} {:<5} {:<11}",
					report.resolution_label,
					report.resolution,
					report.target_fps,
					report.codec,
					status
				);
			},
			MatrixStatus::Failed(err) => {
				tracing::info!(
					"  {:<8} {:<10} {:>6} {:<5} failed: {}",
					report.resolution_label,
					report.resolution,
					report.target_fps,
					report.codec,
					err
				);
			},
		}
	}

	tracing::info!(
		"Average pipeline breakdown (us/frame): additive stages; delta = total - accounted; queue_diag is included in enc_wait"
	);
	tracing::info!(
		"  {:<8} {:<10} {:>6} {:<5} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>10} {:>8} {:>8} {:>6}",
		"label",
		"resolution",
		"target",
		"codec",
		"ch_wait",
		"import",
		"convert",
		"submit",
		"enc_wait",
		"pkt",
		"send",
		"accounted",
		"delta",
		"queue",
		"key"
	);
	for report in reports {
		if let MatrixStatus::Ok(Some(summary)) | MatrixStatus::Interrupted(Some(summary)) = &report.status {
			tracing::info!(
				"  {:<8} {:<10} {:>6} {:<5} {:>8.0} {:>8.0} {:>8.0} {:>8.0} {:>8.0} {:>8.0} {:>8.0} {:>10.0} {:>8.0} {:>8.0} {:>6}",
				report.resolution_label,
				report.resolution,
				report.target_fps,
				report.codec,
				summary.avg_channel_wait_us,
				summary.avg_import_us,
				summary.avg_convert_us,
				summary.submit.avg_us,
				summary.encode_wait.avg_us,
				summary.avg_packetize_us,
				summary.avg_send_us,
				summary.avg_accounted_us(),
				summary.avg_delta_us(),
				summary.avg_consumer_queue_us,
				summary.key_frames,
			);
		}
	}
}

fn boxed_error(message: impl Into<String>) -> Box<dyn std::error::Error> {
	Box::new(std::io::Error::other(message.into()))
}

/// `[frame_limit]` from `--frame-limit` and `--frame-limit-method`.
pub(crate) fn frame_limit(
	args: &Args,
) -> Result<moonshine_core::session::frame_limit::FrameLimitConfig, Box<dyn std::error::Error>> {
	use moonshine_core::session::frame_limit::{FrameLimitConfig, FrameLimitMethod, FrameLimitMode};
	let method = if args.frame_limit_method == "mangohud" {
		FrameLimitMethod::Mangohud
	} else {
		FrameLimitMethod::Proton
	};
	let (mode, fps) = match args.frame_limit.as_str() {
		"off" => (FrameLimitMode::Off, 60),
		"stream" => (FrameLimitMode::Stream, 60),
		rate => (
			FrameLimitMode::Custom,
			rate.parse()
				.map_err(|_| boxed_error("--frame-limit must be off, stream or a frame rate"))?,
		),
	};
	let config = FrameLimitConfig { mode, fps, method };
	config.validate().map_err(boxed_error)?;
	Ok(config)
}
