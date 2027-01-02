//! `moonshine-bench`: stream an application to a local client and measure it.

use clap::Parser;
use moonshine_core::healthcheck::{self, Capabilities};
use moonshine_core::session::compositor::BenchPointer;
use moonshine_core::session::stream::video::{
	BitDepth, ChromaFormat, ColorRange, EncoderPreference, NegotiatedVideoFormat, VideoCodec,
};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser, Debug)]
#[command(name = "moonshine-bench", about = "Benchmark Moonshine's encoding pipeline")]
struct Args {
	/// Run the application with this profile (its own home folder in the sandbox).
	#[arg(long)]
	profile: Option<String>,
	/// Treat this benchmark application as SDR and measure the chosen Auto HDR backend.
	#[arg(long, requires = "hdr", conflicts_with_all = ["desktop", "cycles", "reconnect_cycles", "matrix", "pyrowave_matrix"],
		value_parser = ["auto", "vulkan_itm", "true_hdr"])]
	auto_hdr_backend: Option<String>,
	/// Measure HDR10+ on AV1 Main10 PQ or 10-bit HEVC PQ with NVENC.
	#[arg(long, requires = "hdr", conflicts_with_all = ["desktop", "cycles", "reconnect_cycles", "matrix", "pyrowave_matrix"])]
	hdr10_plus: bool,
	/// Measure Dolby Vision 8.1 on native PQ, limited-range HEVC Main10 4:2:0.
	#[arg(long, requires = "hdr", conflicts_with_all = ["hdr10_plus", "desktop", "cycles", "reconnect_cycles", "matrix", "pyrowave_matrix"])]
	dolby_vision81: bool,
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
	/// Hold back a game's frame callbacks while it has time to spare
	/// (`compositor.late_frame_callbacks`).
	#[arg(long)]
	late_frame_callbacks: bool,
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
	/// PyroWave queue preference; auto prefers async compute on AMD and graphics elsewhere.
	#[arg(long, default_value = "auto", value_parser = ["auto", "graphics", "compute"])]
	pyrowave_queue: String,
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
	/// Pace packets as if this PC had a wired link of this speed in Mb/s; 0: unknown. The packets
	/// still go over loopback.
	#[arg(long, default_value_t = 0)]
	host_link_mbps: u64,
	/// Pace packets as if the client reported a wired link of this speed in Mb/s; 0: unknown, as on
	/// Wi-Fi.
	#[arg(long, default_value_t = 0)]
	client_link_mbps: u64,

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

	/// Chroma sampling mode. In lifecycle cycles, 444 includes HEVC 4:4:4.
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

mod cycles;
mod detach;
mod matrix;
mod report;
mod run;
mod stats;

use self::run::{Workload, run_benchmark};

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

fn main() -> Result<(), Box<dyn std::error::Error>> {
	// The sandbox's helper processes are this binary too (see `moonshine_core::sandbox`).
	moonshine_core::sandbox::run_helper_if_requested();
	// SAFETY: no thread was started yet.
	unsafe { moonshine_core::request_low_latency_encoding() };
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
		matrix::run_matrix(&args).await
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
	let needs_av1_hdr10_plus_probe = args.hdr10_plus && args.codec == "av1";
	if !(args.skip_unsupported || needs_av1_hdr10_plus_probe) {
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
	if args.auto_hdr_backend.is_some() || args.hdr10_plus {
		let format = selected_format(args, parse_codec(&args.codec))?;
		if args.hdr10_plus {
			match format.codec {
				VideoCodec::Hevc if args.encoder == "nvenc" => {},
				VideoCodec::Hevc => return Err(boxed_error("HEVC --hdr10-plus requires --encoder nvenc")),
				VideoCodec::Av1 if format.chroma == ChromaFormat::Yuv420 => {},
				_ => return Err(boxed_error("--hdr10-plus requires 10-bit HEVC PQ or AV1 Main10 PQ")),
			}
		}
		if args.auto_hdr_backend.is_some()
			&& (format.codec != VideoCodec::Hevc
				|| format.bit_depth != BitDepth::Ten
				|| format.chroma != ChromaFormat::Yuv420)
		{
			return Err(boxed_error("--auto-hdr-backend requires HEVC Main10 4:2:0 HDR"));
		}
	}
	let started = unix_now();
	let capabilities = gating_capabilities(args).await?;
	let workload = Workload {
		label: "",
		resolution: args.resolution.clone(),
		fps: args.fps,
		codec: args.codec.clone(),
		duration: args.duration,
	};
	let result = run_benchmark(args, &workload, capabilities.as_ref()).await;
	let record = match &result {
		Ok(report) => report.record.clone(),
		Err(err) => workload.failed(args, err),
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
