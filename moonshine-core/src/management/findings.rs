//! The daemon's reading of a statistics window.
//!
//! [`analyze`] turns one [`StreamStats`] window into [`Finding`]s: which part
//! of the host limits the stream, and what the operator can change. It runs
//! once per published window on the management task, never on a media path,
//! and sees what the host measures plus the client's FEC loss reports.
//! Other problems on the client (decoder speed, display pacing) are outside
//! it.
//!
//! Rules are deliberately conservative: a finding names a cause only when the
//! window's numbers show it, and a window that looks healthy has none.

use moonshine_management::dto::{Finding, GpuStats, StageStats, StreamStats};

/// What the stream was negotiated to deliver.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StreamTarget {
	pub fps: u32,
	pub bitrate_bps: u64,
}

/// A stage this much slower than the frame budget limits the frame rate.
const BOTTLENECK_SHARE: f64 = 0.8;
/// Delivered frames below this share of what was available count as a shortfall.
const SHORTFALL: f64 = 0.9;
/// Share of skipped captures worth reporting.
const SKIPPED_SHARE: f64 = 0.05;
/// Share of composited frames worth reporting.
const COMPOSITED_SHARE: f64 = 0.5;
/// Share of uneven frame times worth reporting under fixed pacing.
const UNEVEN_PERCENT: f64 = 25.0;
/// GPU busy share at which the game and Pyroshine compete for it.
const GPU_SATURATED: f64 = 95.0;
/// Video encode engine busy share at which the encoder hardware is the limit.
const ENCODER_SATURATED: f64 = 90.0;

const GPU_CONTENTION_HINT: &str = "Cap the game's frame rate below the stream's, or lower its graphics settings: \
	 Pyroshine's color conversion and encoding share the GPU with the game.";

/// Findings for one window, warnings first.
pub(crate) fn analyze(stats: &StreamStats, target: &StreamTarget) -> Vec<Finding> {
	if stats.frames == 0 || target.fps == 0 {
		return Vec::new();
	}
	let window = Window::new(stats, target);
	let encoder_bound = window.encoder_bound();
	// A slow encoder already explains a busy GPU and a long pipeline.
	let gpu_saturated = encoder_bound.is_none().then(|| window.gpu_saturated()).flatten();
	let pipeline_latency = encoder_bound.is_none().then(|| window.pipeline_latency()).flatten();
	let mut findings: Vec<_> = [
		encoder_bound,
		gpu_saturated,
		window.frames_skipped(),
		window.send_failures(),
		window.send_backlog(),
		window.client_loss(),
		window.host_queue_drops(),
		pipeline_latency,
		window.game_bound(),
		window.composited(),
		window.uneven_pacing(),
	]
	.into_iter()
	.flatten()
	.collect();
	findings.sort_by_key(|finding| finding.severity != "warning");
	findings
}

/// One statistics window and what its numbers say about the frame rate.
struct Window<'a> {
	stats: &'a StreamStats,
	target: &'a StreamTarget,
	/// Time of one frame at the stream's rate.
	budget_us: f64,
	/// What the pipeline could have delivered: the game's new frames, at most
	/// the stream rate. Static content (no new frames) offers nothing to miss.
	available_fps: f64,
	/// Fewer frames than available were delivered.
	short: bool,
	/// The encoder missed captured frames.
	skipping: bool,
	gpu_busy: Option<f64>,
	encoder_engine: Option<f64>,
	host_drops: u64,
}

impl<'a> Window<'a> {
	fn new(stats: &'a StreamStats, target: &'a StreamTarget) -> Self {
		let target_fps = f64::from(target.fps);
		let source_fps = stats.capture.as_ref().map_or(0.0, |capture| capture.source_fps);
		let available_fps = if source_fps > 0.0 {
			source_fps.min(target_fps)
		} else {
			target_fps
		};
		let skipped = stats.stale_frames_dropped as f64;
		Self {
			stats,
			target,
			budget_us: 1e6 / target_fps,
			available_fps,
			short: stats.fps < available_fps * SHORTFALL,
			skipping: skipped > 0.0 && skipped >= stats.frames as f64 * SKIPPED_SHARE,
			gpu_busy: stats.gpu.as_ref().and_then(|gpu| gpu.busy_percent),
			encoder_engine: stats.gpu.as_ref().and_then(encoder_busy),
			host_drops: stats.network.as_ref().map_or(0, |network| network.host_queue_drops),
		}
	}

	fn stage(&self, id: &str) -> Option<&'a StageStats> {
		self.stats.stages.iter().find(|stage| stage.id == id)
	}

	fn gpu_is_saturated(&self) -> bool {
		self.gpu_busy.is_some_and(|busy| busy >= GPU_SATURATED)
	}

	fn encoder_bound(&self) -> Option<Finding> {
		let encode = self.stage("encode")?;
		if !self.short || encode.p50_us <= self.budget_us * BOTTLENECK_SHARE {
			return None;
		}
		let hint = if self.encoder_engine.is_some_and(|busy| busy >= ENCODER_SATURATED) {
			"The GPU's video encoder is at its limit: lower the resolution, frame rate or bitrate in the client, or \
			 choose a codec this GPU encodes faster."
		} else if self.gpu_is_saturated() {
			GPU_CONTENTION_HINT
		} else {
			"Lower the resolution, frame rate or bitrate in the client, or choose a codec this GPU encodes faster. \
			 A GPU busy rendering the game also slows encoding."
		};
		Some(warning(
			"encoder_bound",
			format!("The encoder cannot keep up with {} fps", self.target.fps),
			format!(
				"Encoding takes {} per frame (p95 {}), against a budget of {} at {} fps; {:.0} fps were delivered.{}",
				millis(encode.p50_us),
				millis(encode.p95_us),
				millis(self.budget_us),
				self.target.fps,
				self.stats.fps,
				gpu_context(self.gpu_busy, self.encoder_engine)
			),
			hint,
		))
	}

	fn gpu_saturated(&self) -> Option<Finding> {
		if !self.gpu_is_saturated() || !(self.short || self.skipping) {
			return None;
		}
		let (gpu, busy) = (self.stats.gpu.as_ref()?, self.gpu_busy?);
		Some(warning(
			"gpu_saturated",
			"The GPU is fully busy",
			format!(
				"The GPU was {busy:.0} % busy{}, and the host {}.",
				attribution(gpu),
				if self.short {
					format!("delivered {:.0} of {:.0} fps", self.stats.fps, self.available_fps)
				} else {
					"skipped captured frames".into()
				}
			),
			GPU_CONTENTION_HINT,
		))
	}

	fn frames_skipped(&self) -> Option<Finding> {
		self.skipping.then(|| {
			warning(
				"frames_skipped",
				"Captured frames were skipped",
				format!(
					"{} captured frames were replaced by newer ones before the encoder could take them ({} encoded).",
					self.stats.stale_frames_dropped, self.stats.frames
				),
				slowest_stage_hint(&self.stats.stages),
			)
		})
	}

	fn send_failures(&self) -> Option<Finding> {
		let failed = self.stats.failed_packets;
		(failed > 0).then(|| {
			warning(
				"send_failures",
				"Video packets failed to send",
				format!(
					"The host's network stack rejected {failed} of {} packets.",
					self.stats.packets + failed
				),
				"Check the host's network interface and route to the client; the service log names the socket error.",
			)
		})
	}

	fn send_backlog(&self) -> Option<Finding> {
		(self.stats.discarded_packets > 0).then(|| {
			warning(
				"send_backlog",
				"The network could not keep up with the bitrate",
				format!(
					"{} packets were discarded before sending at {} (requested {}).",
					self.stats.discarded_packets,
					megabits(self.stats.wire_bitrate_bps),
					megabits(self.target.bitrate_bps as f64)
				),
				"Lower the bitrate in the client, or use a wired connection.",
			)
		})
	}

	fn client_loss(&self) -> Option<Finding> {
		let fec = self
			.stats
			.fec
			.as_ref()
			.filter(|fec| fec.client_unrecoverable_blocks > 0)?;
		let block = (fec.client_reports > 0).then(|| fec.client_block_data_packets / fec.client_reports);
		let parity = if fec.percent_min == fec.percent_max {
			format!("{} %", fec.percent_max)
		} else {
			format!("{}–{} %", fec.percent_min, fec.percent_max)
		};
		let hint = if self.host_drops > 0 {
			"The host's own network queue dropped packets: lower the bitrate, or give the interface the fq qdisc (see \
			 the PyroWave bitrate tip in docs/TIPS.md)."
		} else if fec.client_worst_block_loss_percent > f64::from(fec.percent_max) {
			"Packets were lost after the host, in bursts larger than the parity can repair. Use a wired connection or \
			 a less busy Wi-Fi channel, lower the bitrate, or raise [stream.video] fec_max_percentage."
		} else {
			"Packets were lost after the host. Use a wired connection or a less busy Wi-Fi channel, or lower the \
			 bitrate."
		};
		Some(warning(
			"client_loss",
			format!(
				"The client lost {} block{} of video",
				fec.client_unrecoverable_blocks,
				plural(fec.client_unrecoverable_blocks)
			),
			format!(
				"{} packets were missing; up to {:.0} % of one block{}, with {parity} parity. {} block{} were repaired.",
				fec.client_missing_packets,
				fec.client_worst_block_loss_percent,
				block.map_or(String::new(), |block| format!(" of {block} packets")),
				fec.client_recovered_blocks,
				plural(fec.client_recovered_blocks)
			),
			hint,
		))
	}

	fn host_queue_drops(&self) -> Option<Finding> {
		(self.host_drops > 0).then(|| {
			warning(
				"host_queue_drops",
				"The host's network queue dropped packets",
				format!(
					"The queue of the interface that routes to the client dropped {} packets (all traffic on the \
					 interface).",
					self.host_drops
				),
				"Lower the bitrate, or give the interface the fq qdisc (see the PyroWave bitrate tip in docs/TIPS.md).",
			)
		})
	}

	fn pipeline_latency(&self) -> Option<Finding> {
		let total = self.stage("total")?;
		(total.p95_us > 2.0 * self.budget_us).then(|| {
			info(
				"pipeline_latency",
				"Frames spend several frame times in the host pipeline",
				format!(
					"Capture to send takes {} (p95 {}), against a frame time of {}.",
					millis(total.p50_us),
					millis(total.p95_us),
					millis(self.budget_us)
				),
				Some(slowest_stage_hint(&self.stats.stages)),
			)
		})
	}

	/// The game, not the host, sets the rate: new frames arrive slower than
	/// the stream runs, and the pipeline delivers what arrives.
	fn game_bound(&self) -> Option<Finding> {
		let source_fps = self.stats.capture.as_ref()?.source_fps;
		if source_fps <= 1.0 || source_fps >= f64::from(self.target.fps) * SHORTFALL || self.short {
			return None;
		}
		Some(info(
			"game_bound",
			format!("The game renders {source_fps:.0} fps"),
			format!(
				"The stream runs at {} fps; the game presented new frames at {source_fps:.0} fps and every one was \
				 delivered.",
				self.target.fps
			),
			Some("The game limits the frame rate: check its frame limiter, V-Sync and graphics settings.".into()),
		))
	}

	fn composited(&self) -> Option<Finding> {
		let path = self.stats.capture.as_ref()?.path.as_ref()?;
		let frames = path.direct_frames + path.direct_late_frames + path.composited_frames;
		if frames == 0 || (path.composited_frames as f64) < frames as f64 * COMPOSITED_SHARE {
			return None;
		}
		let reason = path.composition_reasons.first();
		Some(info(
			"composited",
			match reason {
				Some(reason) => format!("Frames are composited: {}", lowercase_first(&reason.label)),
				None => "Frames are composited".into(),
			},
			format!(
				"{:.0} % of frames were composited rather than exported directly, which costs GPU time and latency.",
				path.composited_frames as f64 * 100.0 / frames as f64
			),
			reason.and_then(|reason| reason.hint.clone()),
		))
	}

	fn uneven_pacing(&self) -> Option<Finding> {
		let capture = self.stats.capture.as_ref()?;
		if capture.pacing != "fixed" || capture.source_fps <= 1.0 || capture.uneven_percent <= UNEVEN_PERCENT {
			return None;
		}
		Some(info(
			"uneven_pacing",
			"The game's frame times are uneven",
			format!(
				"{:.0} % of consecutive frame times differ by more than 2 ms (p95 interval {}).",
				capture.uneven_percent,
				millis(capture.interval_p95_us)
			),
			Some(
				"Cap the game's frame rate at or below the stream's, or turn on VRR in the client (Nightjar's Real VRR) \
				 so the host captures frames as the game presents them."
					.into(),
			),
		))
	}
}

fn warning(id: &str, title: impl Into<String>, detail: String, hint: impl Into<String>) -> Finding {
	Finding {
		id: id.into(),
		severity: "warning".into(),
		title: title.into(),
		detail,
		hint: Some(hint.into()),
	}
}

fn info(id: &str, title: impl Into<String>, detail: String, hint: Option<String>) -> Finding {
	Finding {
		id: id.into(),
		severity: "info".into(),
		title: title.into(),
		detail,
		hint,
	}
}

fn plural(count: u64) -> &'static str {
	if count == 1 { "" } else { "s" }
}

/// The video encode engine's busy share: the device's own counter, or else
/// the encode engines Pyroshine used.
fn encoder_busy(gpu: &GpuStats) -> Option<f64> {
	gpu.encoder_busy_percent.or_else(|| {
		let pyroshine = gpu.processes.iter().find(|group| group.role == "pyroshine")?;
		pyroshine
			.engines
			.iter()
			.filter(|engine| engine.class == "video_encode")
			.map(|engine| engine.busy_percent)
			.reduce(f64::max)
	})
}

/// Graphics and compute share of a process group, in percent.
fn render_share(gpu: &GpuStats, role: &str) -> Option<f64> {
	let group = gpu.processes.iter().find(|group| group.role == role)?;
	group
		.engines
		.iter()
		.filter(|engine| engine.class == "graphics" || engine.class == "compute")
		.map(|engine| engine.busy_percent)
		.reduce(|a, b| a + b)
}

/// "; the application used 81 % in graphics and compute and Pyroshine 9 %".
fn attribution(gpu: &GpuStats) -> String {
	match (render_share(gpu, "application"), render_share(gpu, "pyroshine")) {
		(Some(application), Some(pyroshine)) => {
			format!("; the application used {application:.0} % in graphics and compute, Pyroshine {pyroshine:.0} %")
		},
		(Some(application), None) => format!("; the application used {application:.0} % in graphics and compute"),
		(None, Some(pyroshine)) => format!("; Pyroshine used {pyroshine:.0} % in graphics and compute"),
		(None, None) => String::new(),
	}
}

/// " The GPU was 98 % busy and its video encoder 40 %." when known.
fn gpu_context(busy: Option<f64>, encoder: Option<f64>) -> String {
	match (busy, encoder) {
		(Some(busy), Some(encoder)) => format!(" The GPU was {busy:.0} % busy and its video encoder {encoder:.0} %."),
		(Some(busy), None) => format!(" The GPU was {busy:.0} % busy."),
		(None, Some(encoder)) => format!(" The video encoder was {encoder:.0} % busy."),
		(None, None) => String::new(),
	}
}

/// Name the stage that takes longest, excluding the end-to-end total.
fn slowest_stage_hint(stages: &[StageStats]) -> String {
	match stages
		.iter()
		.filter(|stage| stage.id != "total")
		.max_by(|a, b| a.p95_us.total_cmp(&b.p95_us))
	{
		Some(stage) => format!(
			"The slowest stage is {} (p95 {}); see the pipeline table.",
			lowercase_first(&stage.label),
			millis(stage.p95_us)
		),
		None => "See the pipeline table for the slowest stage.".into(),
	}
}

fn lowercase_first(text: &str) -> String {
	let mut chars = text.chars();
	let Some(first) = chars.next() else {
		return String::new();
	};
	// Keep acronyms ("DMA-BUF import") intact.
	if chars.clone().next().is_some_and(char::is_lowercase) {
		first.to_lowercase().chain(chars).collect()
	} else {
		text.to_string()
	}
}

fn millis(micros: f64) -> String {
	format!("{:.1} ms", micros / 1000.0)
}

fn megabits(bps: f64) -> String {
	format!("{:.0} Mbit/s", bps / 1e6)
}

#[cfg(test)]
mod tests {
	use moonshine_management::dto::{CapturePathStats, CaptureStats, CompositionReason};

	use super::*;

	const TARGET: StreamTarget = StreamTarget {
		fps: 60,
		bitrate_bps: 50_000_000,
	};

	fn stage(id: &str, p50_ms: f64, p95_ms: f64) -> StageStats {
		StageStats {
			id: id.into(),
			label: match id {
				"encode" => "Encode",
				"import" => "DMA-BUF import",
				"total" => "Total pipeline",
				_ => "Other",
			}
			.into(),
			avg_us: p50_ms * 1000.0,
			p50_us: p50_ms * 1000.0,
			p95_us: p95_ms * 1000.0,
			max_us: p95_ms * 1000.0,
		}
	}

	fn capture(source_fps: f64) -> CaptureStats {
		CaptureStats {
			pacing: "fixed".into(),
			source_fps,
			interval_p50_us: 16_667.0,
			interval_p95_us: 17_000.0,
			interval_p99_us: 17_000.0,
			interval_max_us: 17_000.0,
			interval_stddev_us: 100.0,
			uneven_percent: 0.0,
			content_age_p50_us: 1_000.0,
			content_age_p95_us: 2_000.0,
			path: Some(CapturePathStats {
				current: "direct".into(),
				direct_frames: 60,
				direct_late_frames: 0,
				composited_frames: 0,
				composition_reasons: Vec::new(),
			}),
		}
	}

	/// A healthy 60 fps window.
	fn healthy() -> StreamStats {
		StreamStats {
			auto_hdr: None,
			epoch: 1,
			at_ms: 0,
			window_ms: 1000,
			frames: 60,
			fps: 60.0,
			key_frames: 0,
			encoded_bitrate_bps: 40e6,
			wire_bitrate_bps: 44e6,
			transport_overhead_percent: Some(10.0),
			packets: 4000,
			failed_packets: 0,
			discarded_packets: 0,
			stale_frames_dropped: 0,
			samples_dropped: 0,
			stages: vec![
				stage("import", 0.2, 0.3),
				stage("encode", 4.0, 5.0),
				stage("total", 6.0, 8.0),
			],
			capture: Some(capture(60.0)),
			findings: Vec::new(),
			gpu: None,
			fec: None,
			network: None,
		}
	}

	fn gpu(busy: f64, encoder: Option<f64>, application_gfx: f64, pyroshine_compute: f64) -> GpuStats {
		use moonshine_management::dto::{GpuEngineStats, GpuProcessStats};
		let group = |role: &str, engine: &str, class: &str, busy_percent: f64| GpuProcessStats {
			role: role.into(),
			label: role.into(),
			engines: vec![GpuEngineStats {
				engine: engine.into(),
				class: class.into(),
				busy_percent,
			}],
			vram_bytes: None,
		};
		GpuStats {
			driver: "amdgpu".into(),
			source: "sysfs".into(),
			busy_percent: Some(busy),
			encoder_busy_percent: encoder,
			core_clock_mhz: None,
			memory_clock_mhz: None,
			temperature_c: None,
			hotspot_c: None,
			power_w: None,
			power_limit_w: None,
			vram_used_bytes: None,
			vram_total_bytes: None,
			processes: vec![
				group("application", "gfx", "graphics", application_gfx),
				group("pyroshine", "compute", "compute", pyroshine_compute),
			],
		}
	}

	fn ids(stats: &StreamStats) -> Vec<String> {
		analyze(stats, &TARGET).into_iter().map(|finding| finding.id).collect()
	}

	#[test]
	fn a_healthy_window_has_no_findings() {
		assert!(ids(&healthy()).is_empty());
		// Static content (no new frames) is not a shortfall either.
		let mut idle = healthy();
		idle.capture = Some(capture(0.0));
		assert!(ids(&idle).is_empty());
	}

	#[test]
	fn a_slow_encoder_that_misses_frames_is_named() {
		let mut stats = healthy();
		stats.fps = 41.0;
		stats.stages = vec![stage("encode", 22.0, 26.0), stage("total", 25.0, 30.0)];
		assert_eq!(ids(&stats), ["encoder_bound"], "latency is explained by the encoder");
		// The same encode time without a shortfall (pipelined) is no finding.
		stats.fps = 60.0;
		assert!(!ids(&stats).contains(&"encoder_bound".to_string()));
	}

	#[test]
	fn a_saturated_encoder_or_gpu_explains_a_slow_encoder() {
		let mut stats = healthy();
		stats.fps = 41.0;
		stats.stages = vec![stage("encode", 22.0, 26.0), stage("total", 25.0, 30.0)];
		stats.gpu = Some(gpu(60.0, Some(97.0), 40.0, 10.0));
		let findings = analyze(&stats, &TARGET);
		assert_eq!(findings.len(), 1);
		assert!(
			findings[0]
				.detail
				.ends_with("The GPU was 60 % busy and its video encoder 97 %.")
		);
		assert!(
			findings[0]
				.hint
				.as_deref()
				.unwrap()
				.starts_with("The GPU's video encoder is at its limit")
		);

		stats.gpu = Some(gpu(99.0, Some(30.0), 85.0, 8.0));
		let findings = analyze(&stats, &TARGET);
		assert_eq!(ids(&stats), ["encoder_bound"], "one finding, not two");
		assert_eq!(findings[0].hint.as_deref(), Some(GPU_CONTENTION_HINT));
	}

	#[test]
	fn a_full_gpu_that_costs_frames_is_attributed() {
		let mut stats = healthy();
		stats.fps = 45.0;
		stats.gpu = Some(gpu(99.0, None, 84.6, 7.2));
		let findings = analyze(&stats, &TARGET);
		assert_eq!(findings[0].id, "gpu_saturated");
		assert_eq!(
			findings[0].detail,
			"The GPU was 99 % busy; the application used 85 % in graphics and compute, Pyroshine 7 %, and the host \
			 delivered 45 of 60 fps."
		);
		// A busy GPU that costs nothing is no finding.
		stats.fps = 60.0;
		assert!(ids(&stats).is_empty());
		// Without a busy counter (Intel), nothing is concluded.
		stats.fps = 45.0;
		stats.gpu.as_mut().unwrap().busy_percent = None;
		assert!(!ids(&stats).contains(&"gpu_saturated".to_string()));
	}

	#[test]
	fn the_encoder_engine_falls_back_to_pyroshines_encode_time() {
		let mut gpu = gpu(50.0, None, 10.0, 10.0);
		assert_eq!(encoder_busy(&gpu), None);
		gpu.processes[1]
			.engines
			.push(moonshine_management::dto::GpuEngineStats {
				engine: "enc".into(),
				class: "video_encode".into(),
				busy_percent: 93.0,
			});
		assert_eq!(encoder_busy(&gpu), Some(93.0));
	}

	#[test]
	fn a_game_below_the_stream_rate_is_game_bound_when_every_frame_is_delivered() {
		let mut stats = healthy();
		stats.fps = 38.0;
		stats.capture = Some(capture(38.0));
		assert_eq!(ids(&stats), ["game_bound"]);
		// When the host also misses the game's frames, it is not the game.
		stats.fps = 20.0;
		assert!(!ids(&stats).contains(&"game_bound".to_string()));
	}

	/// Loss the client reports names the burst against the parity, and the
	/// hint follows where the packets were lost.
	#[test]
	fn client_loss_names_the_burst_and_where_it_happened() {
		use moonshine_management::dto::{FecStats, NetworkStats};
		let mut stats = healthy();
		stats.fec = Some(FecStats {
			percent_avg: 20.0,
			percent_min: 20,
			percent_max: 20,
			requested_percent_max: 20,
			client_reports: 4,
			client_missing_packets: 150,
			client_recovered_blocks: 1,
			client_unrecoverable_blocks: 3,
			client_worst_block_loss_percent: 35.0,
			client_block_data_packets: 724,
			..Default::default()
		});
		let findings = analyze(&stats, &TARGET);
		assert_eq!(findings[0].id, "client_loss");
		assert_eq!(findings[0].title, "The client lost 3 blocks of video");
		assert!(
			findings[0]
				.detail
				.contains("up to 35 % of one block of 181 packets, with 20 % parity"),
			"{}",
			findings[0].detail
		);
		assert!(findings[0].hint.as_ref().unwrap().contains("fec_max_percentage"));

		stats.network = Some(NetworkStats {
			host_queue_drops: 16,
			..Default::default()
		});
		let ids = ids(&stats);
		assert_eq!(ids, ["client_loss", "host_queue_drops"]);
		let findings = analyze(&stats, &TARGET);
		assert!(findings[0].hint.as_ref().unwrap().contains("fq qdisc"));

		// Repaired loss alone is not a finding.
		stats.network = None;
		stats.fec.as_mut().unwrap().client_unrecoverable_blocks = 0;
		assert!(analyze(&stats, &TARGET).is_empty());
	}

	#[test]
	fn transport_failures_are_warnings_listed_first() {
		let mut stats = healthy();
		stats.discarded_packets = 12;
		stats.failed_packets = 3;
		stats.capture.as_mut().unwrap().uneven_percent = 40.0;
		let findings = analyze(&stats, &TARGET);
		let ids: Vec<_> = findings.iter().map(|finding| finding.id.as_str()).collect();
		assert_eq!(ids, ["send_failures", "send_backlog", "uneven_pacing"]);
		assert!(findings[1].detail.contains("50 Mbit/s"), "{}", findings[1].detail);
	}

	#[test]
	fn mostly_composited_windows_name_the_main_reason_and_its_hint() {
		let mut stats = healthy();
		stats.capture.as_mut().unwrap().path = Some(CapturePathStats {
			current: "mixed".into(),
			direct_frames: 10,
			direct_late_frames: 0,
			composited_frames: 50,
			composition_reasons: vec![CompositionReason {
				id: "scaling".into(),
				label: "The game renders at a different resolution than the stream".into(),
				hint: Some("Run the game fullscreen.".into()),
				frames: 50,
			}],
		});
		let findings = analyze(&stats, &TARGET);
		assert_eq!(findings.len(), 1);
		assert_eq!(
			findings[0].title,
			"Frames are composited: the game renders at a different resolution than the stream"
		);
		assert_eq!(findings[0].hint.as_deref(), Some("Run the game fullscreen."));
		assert!(findings[0].detail.starts_with("83 %"));
	}

	#[test]
	fn skipped_frames_point_at_the_slowest_stage() {
		let mut stats = healthy();
		stats.stale_frames_dropped = 10;
		let findings = analyze(&stats, &TARGET);
		assert_eq!(findings[0].id, "frames_skipped");
		assert_eq!(
			findings[0].hint.as_deref(),
			Some("The slowest stage is encode (p95 5.0 ms); see the pipeline table.")
		);
	}

	#[test]
	fn high_latency_without_a_slow_encoder_is_reported_once() {
		let mut stats = healthy();
		stats.stages = vec![
			stage("import", 30.0, 40.0),
			stage("encode", 4.0, 5.0),
			stage("total", 36.0, 45.0),
		];
		let findings = analyze(&stats, &TARGET);
		assert_eq!(findings.len(), 1);
		assert_eq!(findings[0].id, "pipeline_latency");
		assert!(findings[0].hint.as_deref().unwrap().contains("DMA-BUF import"));
	}
}
