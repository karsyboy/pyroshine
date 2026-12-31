//! Persistent session history.
//!
//! Every session is recorded with what was negotiated, its disconnects and
//! resumes, how it ended and a summary of the host's statistics windows. Only
//! host-side measurements and sanitized identities are kept: no keys,
//! credentials, PINs or packet contents. The client's address (and the
//! operator's name for it) is recorded unless `[history]
//! record_client_address` is off.
//!
//! Recording never touches a media path and never waits for storage:
//!
//! - The [`Recorder`] follows the management session snapshots and statistics
//!   windows in memory. It produces a row write when a session opens, when
//!   its client disconnects or resumes, every [`CHECKPOINT_WINDOWS`] windows
//!   of streaming (so a session Pyroshine stops during keeps its graphs), and
//!   when it ends. Each window also extends the session's bounded
//!   [`Timeline`], stored in its own column and read only for one session.
//! - Writes go to one writer thread over a bounded channel with `try_send`;
//!   when the thread is behind (a slow disk), the write is dropped and
//!   counted, the stream is unaffected.
//! - The writer owns the SQLite database (`history.sqlite3` beside
//!   `state.toml`). It applies retention after every write (age and count),
//!   migrates by `user_version`, and replaces a database that fails its
//!   integrity check (the damaged file is kept beside it). When storage fails
//!   (read-only, full disk), the error is reported to the web interface and
//!   recording continues to be attempted; history never stops a session.
//!
//! A session in a profile also records how long it was played, for the
//! Profiles page ([`play`]).
//!
//! A session that was still open when Pyroshine stopped is closed at the
//! next start with the reason `interrupted`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime};

use moonshine_management::ManagementError;
use moonshine_management::dto::{
	FecSummary, FindingCount, HistoryEntry, HistoryEvent, HistoryMode, HistoryPage, HistoryStop, HistoryVideo,
	NetworkStats, PerformanceSummary, PlayTimesSnapshot, SessionDetails, SessionPhase, SessionSnapshot, StageSummary,
	StreamStats, TimelinePoint,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::telemetry::unix_millis;
use super::timeline::Timeline;

mod play;

pub(crate) use self::play::Game;
use self::play::{Periods, Play, Totals};

/// `[history]`: the session history.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HistoryConfig {
	/// Record finished sessions.
	pub enabled: bool,
	/// Sessions older than this are removed.
	pub retention_days: u32,
	/// At most this many sessions are kept; the oldest are removed first.
	pub max_sessions: u32,
	/// Record the client's address (and the name you gave that client).
	pub record_client_address: bool,
}

impl Default for HistoryConfig {
	fn default() -> Self {
		Self {
			enabled: true,
			retention_days: 90,
			max_sessions: 1000,
			record_client_address: true,
		}
	}
}

pub const RETENTION_DAYS: std::ops::RangeInclusive<u32> = 1..=3650;
pub const MAX_SESSIONS: std::ops::RangeInclusive<u32> = 10..=100_000;

impl HistoryConfig {
	pub(crate) fn validate(&self) -> Result<(), String> {
		if !RETENTION_DAYS.contains(&self.retention_days) {
			return Err(format!(
				"history.retention_days must be between {} and {}, not {}",
				RETENTION_DAYS.start(),
				RETENTION_DAYS.end(),
				self.retention_days
			));
		}
		if !MAX_SESSIONS.contains(&self.max_sessions) {
			return Err(format!(
				"history.max_sessions must be between {} and {}, not {}",
				MAX_SESSIONS.start(),
				MAX_SESSIONS.end(),
				self.max_sessions
			));
		}
		Ok(())
	}
}

/// Where the database lives: beside the pairing state.
pub(crate) fn history_path(state_path: &Path) -> PathBuf {
	crate::durable::directory(state_path).join("history.sqlite3")
}

/// Writes waiting for the writer thread before new ones are dropped.
const QUEUE: usize = 64;
/// Events kept per session.
const MAX_EVENTS: usize = 32;
/// Findings kept per session summary.
const MAX_FINDINGS: usize = 8;
/// Statistics windows (about seconds of streaming) between writes of a
/// running session, so one Pyroshine stops during keeps most of its timeline.
const CHECKPOINT_WINDOWS: u32 = 120;
/// Longest a page query may take before the web interface reports it.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
const SCHEMA_VERSION: i32 = 1;

/// A row write produced by the [`Recorder`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Write {
	/// Identifies the session's row across writes.
	pub key: String,
	pub entry: HistoryEntry,
	/// Only of a session in a profile. A write without one keeps what is stored.
	play: Option<Play>,
	/// The session ended with this write.
	pub finished: bool,
}

#[derive(Default)]
struct StageTotal {
	label: String,
	weighted_us: f64,
	frames: u64,
	p95_max_us: f64,
}

/// Running totals of a session's statistics windows.
#[derive(Default)]
struct Accumulator {
	windows: u32,
	streaming_ms: u64,
	frames: u64,
	fps_min: Option<f64>,
	encoded_bits: f64,
	wire_bits: f64,
	stale: u64,
	failed: u64,
	discarded: u64,
	stages: BTreeMap<String, StageTotal>,
	gpu_busy: (f64, u32),
	encoder_busy: (f64, u32),
	temperature_max: Option<f64>,
	findings: BTreeMap<String, FindingCount>,
	key_frames: u64,
	source_fps: (f64, u32),
	captured_frames: u64,
	composited_frames: u64,
	samples_dropped: u64,
	fec: FecTotal,
	network: NetworkTotal,
}

#[derive(Default)]
struct NetworkTotal {
	windows: u32,
	/// Round-trip averages weighted by window, and the highest.
	rtt: (f64, u32),
	rtt_max: Option<f64>,
	socket_waits: u64,
	socket_wait_ms: f64,
	host_queue_drops: u64,
	idr_requests: u64,
	reference_invalidations: u64,
	audio_underruns: u64,
}

#[derive(Default)]
struct FecTotal {
	/// Windows that reported FEC, frames they covered and their weighted
	/// percentage.
	windows: u32,
	frames: u64,
	weighted_percent: f64,
	percent_max: u8,
	protected_ms: u64,
	client_reports: u64,
	client_missing_packets: u64,
	client_recovered_blocks: u64,
	client_unrecoverable_blocks: u64,
	windows_with_loss: u32,
	windows_with_unrecoverable_loss: u32,
	worst_block_loss_percent: f64,
	block_data_packets: u64,
	at_max_ms: u64,
}

impl Accumulator {
	/// Add a window; `fec_max` is the configured maximum parity, when known.
	fn add(&mut self, stats: &StreamStats, fec_max: Option<u8>) {
		self.windows += 1;
		self.streaming_ms += stats.window_ms;
		self.frames += stats.frames;
		self.fps_min = Some(self.fps_min.map_or(stats.fps, |min| min.min(stats.fps)));
		let seconds = stats.window_ms as f64 / 1000.0;
		self.encoded_bits += stats.encoded_bitrate_bps * seconds;
		self.wire_bits += stats.wire_bitrate_bps * seconds;
		self.stale += stats.stale_frames_dropped;
		self.failed += stats.failed_packets;
		self.discarded += stats.discarded_packets;
		for stage in &stats.stages {
			let total = self.stages.entry(stage.id.clone()).or_default();
			total.label.clone_from(&stage.label);
			total.weighted_us += stage.avg_us * stats.frames as f64;
			total.frames += stats.frames;
			total.p95_max_us = total.p95_max_us.max(stage.p95_us);
		}
		if let Some(gpu) = &stats.gpu {
			if let Some(busy) = gpu.busy_percent {
				self.gpu_busy.0 += busy;
				self.gpu_busy.1 += 1;
			}
			if let Some(busy) = gpu.encoder_busy_percent {
				self.encoder_busy.0 += busy;
				self.encoder_busy.1 += 1;
			}
			if let Some(temperature) = gpu.temperature_c {
				self.temperature_max = Some(self.temperature_max.map_or(temperature, |max| max.max(temperature)));
			}
		}
		self.key_frames += stats.key_frames;
		self.samples_dropped += stats.samples_dropped;
		if let Some(capture) = &stats.capture {
			if capture.source_fps > 0.0 {
				self.source_fps.0 += capture.source_fps;
				self.source_fps.1 += 1;
			}
			if let Some(path) = &capture.path {
				self.captured_frames += path.direct_frames + path.direct_late_frames + path.composited_frames;
				self.composited_frames += path.composited_frames;
			}
		}
		if let Some(fec) = &stats.fec {
			let total = &mut self.fec;
			total.windows += 1;
			total.frames += stats.frames;
			total.weighted_percent += fec.percent_avg * stats.frames as f64;
			total.percent_max = total.percent_max.max(fec.percent_max);
			if fec.percent_max > 0 {
				total.protected_ms += stats.window_ms;
			}
			total.client_reports += fec.client_reports;
			total.client_missing_packets += fec.client_missing_packets;
			total.client_recovered_blocks += fec.client_recovered_blocks;
			total.client_unrecoverable_blocks += fec.client_unrecoverable_blocks;
			total.windows_with_loss += u32::from(fec.client_missing_packets > 0);
			total.windows_with_unrecoverable_loss += u32::from(fec.client_unrecoverable_blocks > 0);
			total.worst_block_loss_percent = total.worst_block_loss_percent.max(fec.client_worst_block_loss_percent);
			total.block_data_packets += fec.client_block_data_packets;
			if fec_max.is_some_and(|max| max > 0 && fec.percent_max >= max) {
				total.at_max_ms += stats.window_ms;
			}
		}
		if let Some(network) = &stats.network {
			let total = &mut self.network;
			total.windows += 1;
			if let Some(rtt) = network.rtt_avg_ms {
				total.rtt.0 += rtt;
				total.rtt.1 += 1;
			}
			if let Some(rtt) = network.rtt_max_ms {
				total.rtt_max = Some(total.rtt_max.map_or(rtt, |max: f64| max.max(rtt)));
			}
			total.socket_waits += network.socket_waits;
			total.socket_wait_ms += network.socket_wait_ms;
			total.host_queue_drops += network.host_queue_drops;
			total.idr_requests += network.idr_requests;
			total.reference_invalidations += network.reference_invalidations;
			total.audio_underruns += network.audio_underruns;
		}
		for finding in &stats.findings {
			let count = self.findings.entry(finding.id.clone()).or_insert_with(|| FindingCount {
				id: finding.id.clone(),
				severity: finding.severity.clone(),
				title: finding.title.clone(),
				windows: 0,
			});
			count.windows += 1;
		}
	}

	fn summary(&self) -> Option<PerformanceSummary> {
		if self.windows == 0 || self.streaming_ms == 0 {
			return None;
		}
		let seconds = self.streaming_ms as f64 / 1000.0;
		let average = |(sum, count): (f64, u32)| (count > 0).then(|| sum / f64::from(count));
		let mut findings: Vec<_> = self.findings.values().cloned().collect();
		findings.sort_by(|a, b| b.windows.cmp(&a.windows).then_with(|| a.id.cmp(&b.id)));
		findings.truncate(MAX_FINDINGS);
		Some(PerformanceSummary {
			windows: self.windows,
			streaming_ms: self.streaming_ms,
			frames: self.frames,
			fps_avg: self.frames as f64 / seconds,
			fps_min: self.fps_min.unwrap_or_default(),
			encoded_bitrate_avg_bps: self.encoded_bits / seconds,
			wire_bitrate_avg_bps: self.wire_bits / seconds,
			stale_frames_dropped: self.stale,
			failed_packets: self.failed,
			discarded_packets: self.discarded,
			stages: self
				.stages
				.iter()
				.filter(|(_, total)| total.frames > 0)
				.map(|(id, total)| StageSummary {
					id: id.clone(),
					label: total.label.clone(),
					avg_us: total.weighted_us / total.frames as f64,
					p95_max_us: total.p95_max_us,
				})
				.collect(),
			gpu_busy_avg_percent: average(self.gpu_busy),
			encoder_busy_avg_percent: average(self.encoder_busy),
			gpu_temperature_max_c: self.temperature_max,
			findings,
			key_frames: Some(self.key_frames),
			source_fps_avg: average(self.source_fps),
			composited_percent: (self.captured_frames > 0)
				.then_some(self.composited_frames as f64 * 100.0 / self.captured_frames as f64),
			samples_dropped: Some(self.samples_dropped),
			fec: (self.fec.windows > 0).then(|| FecSummary {
				percent_avg: if self.fec.frames > 0 {
					self.fec.weighted_percent / self.fec.frames as f64
				} else {
					0.0
				},
				percent_max: self.fec.percent_max,
				protected_ms: self.fec.protected_ms,
				client_reports: self.fec.client_reports,
				client_missing_packets: self.fec.client_missing_packets,
				client_recovered_blocks: self.fec.client_recovered_blocks,
				client_unrecoverable_blocks: self.fec.client_unrecoverable_blocks,
				windows_with_loss: self.fec.windows_with_loss,
				windows_with_unrecoverable_loss: self.fec.windows_with_unrecoverable_loss,
				worst_block_loss_percent: self.fec.worst_block_loss_percent,
				block_data_packets_avg: (self.fec.client_reports > 0)
					.then_some(self.fec.block_data_packets as f64 / self.fec.client_reports as f64),
				at_max_ms: self.fec.at_max_ms,
			}),
			network: (self.network.windows > 0).then(|| NetworkStats {
				rtt_avg_ms: average(self.network.rtt),
				rtt_max_ms: self.network.rtt_max,
				socket_waits: self.network.socket_waits,
				socket_wait_ms: self.network.socket_wait_ms,
				host_queue_drops: self.network.host_queue_drops,
				idr_requests: self.network.idr_requests,
				reference_invalidations: self.network.reference_invalidations,
				audio_underruns: self.network.audio_underruns,
			}),
		})
	}
}

struct Open {
	key: String,
	entry: HistoryEntry,
	phase: SessionPhase,
	stats: Accumulator,
	timeline: Timeline,
	play: Option<Play>,
	/// Windows since the last write.
	unsaved_windows: u32,
}

impl Open {
	/// A row write of the session as it stands, with its timeline.
	fn write(&mut self, finished: bool) -> Write {
		self.unsaved_windows = 0;
		let timeline = self.timeline.snapshot();
		Write {
			key: self.key.clone(),
			entry: HistoryEntry {
				timeline: (!timeline.is_empty()).then_some(timeline),
				..self.entry.clone()
			},
			play: self.play.clone(),
			finished,
		}
	}
}

/// Follows session snapshots and statistics; see the module documentation.
pub(crate) struct Recorder {
	open: Option<Open>,
	record_address: bool,
}

fn push_event(entry: &mut HistoryEntry, at_ms: u64, kind: &str, detail: Option<String>) {
	if entry.events.len() < MAX_EVENTS {
		entry.events.push(HistoryEvent {
			at_ms,
			kind: kind.into(),
			detail,
		});
	}
}

impl Recorder {
	pub(crate) fn new(record_address: bool) -> Self {
		Self {
			open: None,
			record_address,
		}
	}

	fn update(&mut self, details: &SessionDetails, label: Option<String>, now_ms: u64) {
		let open = self.open.as_mut().expect("open session");
		let entry = &mut open.entry;
		entry.application.clone_from(&details.application.title);
		entry.foreground_application = details
			.foreground_application
			.as_ref()
			.map(|foreground| foreground.title.clone())
			.filter(|title| *title != details.application.title)
			.or(entry.foreground_application.take());
		if self.record_address {
			entry.client_address = Some(details.client_address.clone());
			if label.is_some() {
				entry.client_label = label;
			}
		}
		entry.requested = Some(HistoryMode {
			width: details.requested.width,
			height: details.requested.height,
			refresh_rate: details.requested.refresh_rate,
			hdr: details.requested.hdr,
		});
		if let Some(video) = &details.video {
			let previous = entry.video.take();
			entry.video = Some(HistoryVideo {
				codec: video.codec.clone(),
				codec_label: video.codec_label.clone(),
				chroma: video.chroma.clone(),
				bit_depth: video.bit_depth,
				hdr: video.dynamic_range != "SDR",
				width: video.width,
				height: video.height,
				fps: video.fps,
				bitrate_bps: video.bitrate_bps,
				encoder: video.encoder.as_ref().map(|encoder| encoder.backend_label.clone()),
				gpu: video.encoder.as_ref().map(|encoder| encoder.gpu.clone()),
				packet_size: Some(video.packet_size),
				encrypted: Some(video.encrypted),
				transport: video.transport.clone(),
			});
			// A resumed client may negotiate another mode; the entry keeps the
			// latest, so the change is recorded as an event.
			if let (Some(before), Some(after)) = (previous, entry.video.as_ref()) {
				let describe = |video: &HistoryVideo| {
					format!(
						"{}×{} @ {} fps, {} {} {}-bit{}, {} Mb/s",
						video.width,
						video.height,
						video.fps,
						video.codec_label,
						video.chroma,
						video.bit_depth,
						if video.hdr { " HDR" } else { "" },
						video.bitrate_bps / 1_000_000
					)
				};
				let (from, to) = (describe(&before), describe(after));
				if from != to {
					push_event(entry, now_ms, "video_changed", Some(format!("{from} → {to}")));
				}
			}
		}
		if let Some(audio) = &details.audio {
			entry.audio_channels = Some(audio.channels);
		}
	}

	fn finish(&mut self, snapshot: &SessionSnapshot, now_ms: u64) -> Option<Write> {
		let mut open = self.open.take()?;
		let stop = snapshot
			.last_stop
			.as_ref()
			.filter(|stop| stop.epoch == open.entry.epoch);
		let ended = stop.map_or(now_ms, |stop| stop.at_ms);
		open.entry.ended_at_ms = Some(ended.max(open.entry.started_at_ms));
		open.entry.stop = Some(match stop {
			Some(stop) => HistoryStop {
				reason: stop.reason.clone(),
				message: stop.message.clone(),
				detail: stop.detail.clone(),
				hint: stop.hint.clone(),
				unexpected: stop.unexpected,
			},
			None => HistoryStop {
				reason: "unknown".into(),
				message: "The session ended without a reported reason.".into(),
				detail: None,
				hint: None,
				unexpected: false,
			},
		});
		let detail = open.entry.stop.as_ref().map(|stop| stop.message.clone());
		push_event(&mut open.entry, ended, "stopped", detail);
		open.entry.performance = open.stats.summary();
		Some(open.write(true))
	}

	/// Follow a session snapshot. `label` names the client at an address.
	pub(crate) fn observe(
		&mut self,
		snapshot: &SessionSnapshot,
		now_ms: u64,
		label: impl Fn(&str) -> Option<String>,
	) -> Vec<Write> {
		let mut writes = Vec::new();
		match &snapshot.session {
			Some(details) => {
				if self.open.as_ref().is_some_and(|open| open.entry.epoch != details.epoch) {
					writes.extend(self.finish(snapshot, now_ms));
				}
				let opened = self.open.is_none();
				if opened {
					self.open = Some(Open {
						key: format!("{}-{}", details.started_at_ms, details.epoch),
						entry: HistoryEntry {
							id: 0,
							epoch: details.epoch,
							application: details.application.title.clone(),
							foreground_application: None,
							client_address: None,
							client_label: None,
							profile: None,
							started_at_ms: details.started_at_ms,
							ended_at_ms: None,
							requested: None,
							video: None,
							audio_channels: None,
							disconnects: 0,
							reconnects: 0,
							events: Vec::new(),
							stop: None,
							performance: None,
							server_version: Some(env!("CARGO_PKG_VERSION").into()),
							timeline: None,
						},
						phase: snapshot.phase,
						stats: Accumulator::default(),
						timeline: Timeline::new(),
						play: None,
						unsaved_windows: 0,
					});
				}
				let mut changed = opened;
				if let Some(open) = &mut self.open
					&& let Some(profile) = &details.profile
					&& open.entry.profile.is_none()
					// The player may choose it after the session began.
					&& !details.choosing_profile
				{
					open.entry.profile = Some(profile.clone());
					open.play = Some(Play::new(&profile.id));
					changed = true;
				}
				let label = self.record_address.then(|| label(&details.client_address)).flatten();
				self.update(details, label, now_ms);
				let open = self.open.as_mut().expect("open session");
				let previous = std::mem::replace(&mut open.phase, snapshot.phase);
				match (previous, snapshot.phase) {
					(SessionPhase::Streaming, SessionPhase::ClientDisconnected) => {
						open.entry.disconnects += 1;
						push_event(&mut open.entry, now_ms, "disconnected", None);
						changed = true;
					},
					(SessionPhase::ClientDisconnected | SessionPhase::Reconnecting, SessionPhase::Streaming) => {
						open.entry.reconnects += 1;
						push_event(&mut open.entry, now_ms, "reconnected", None);
						changed = true;
					},
					// The negotiated mode arrives with the first stream.
					(SessionPhase::Starting, SessionPhase::Streaming) => changed = true,
					_ => {},
				}
				if changed {
					writes.push(open.write(false));
				}
			},
			// Teardown in progress: the stop arrives with the next snapshot.
			None if snapshot.phase == SessionPhase::Stopping => {},
			None => writes.extend(self.finish(snapshot, now_ms)),
		}
		writes
	}

	/// What is played from now on in the session `epoch`, if that is the open one and in a profile.
	fn set_game(&mut self, epoch: u64, game: Option<Game>) {
		let open = self.open.as_mut().filter(|open| open.entry.epoch == epoch);
		if let Some(play) = open.and_then(|open| open.play.as_mut()) {
			play.set_game(game);
		}
	}

	/// `profile` was deleted: its last session may still have to be written.
	fn forget_play(&mut self, profile: &str) {
		if let Some(open) = &mut self.open {
			open.play.take_if(|play| play.is_in(profile));
		}
	}

	/// Count a statistics window as played. Nobody plays while the game is paused.
	fn observe_play(&mut self, stats: &StreamStats, paused: bool) {
		let open = self.open.as_mut().filter(|open| open.entry.epoch == stats.epoch);
		if let Some(play) = open.and_then(|open| open.play.as_mut())
			&& !paused
		{
			play.add(stats.at_ms, stats.window_ms);
		}
	}

	/// Add a statistics window; returns a checkpoint write every
	/// [`CHECKPOINT_WINDOWS`] windows.
	pub(crate) fn observe_stats(&mut self, stats: &StreamStats) -> Option<Write> {
		let open = self.open.as_mut().filter(|open| open.entry.epoch == stats.epoch)?;
		let fec_max = open
			.entry
			.video
			.as_ref()
			.and_then(|video| video.transport.as_ref())
			.map(|transport| transport.fec_max_percentage);
		open.stats.add(stats, fec_max);
		open.timeline.add(stats);
		open.unsaved_windows += 1;
		(open.unsaved_windows >= CHECKPOINT_WINDOWS).then(|| {
			open.entry.performance = open.stats.summary();
			open.write(false)
		})
	}
}

/// The SQLite database. Used only by the writer thread (and tests).
struct Store {
	connection: Connection,
	retention: Duration,
	max_sessions: u32,
}

fn corrupt(error: &rusqlite::Error) -> bool {
	matches!(
		error.sqlite_error_code(),
		Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
	)
}

impl Store {
	/// Open (creating or migrating) the database at `path`. A database that
	/// fails its integrity check is moved aside and replaced.
	fn open(path: &Path, config: &HistoryConfig, now: SystemTime) -> Result<Self, String> {
		match Self::open_checked(path, config) {
			Ok(store) => Ok(store),
			Err(error) if error.1 => {
				let aside = path.with_extension(format!(
					"sqlite3.corrupt-{}",
					now.duration_since(SystemTime::UNIX_EPOCH)
						.map_or(0, |elapsed| elapsed.as_secs())
				));
				tracing::warn!(
					path = %path.display(),
					aside = %aside.display(),
					"The session history is damaged ({}); starting a new one and keeping the old file",
					error.0
				);
				std::fs::rename(path, &aside)
					.map_err(|error| format!("Cannot move the damaged history aside: {error}"))?;
				for suffix in ["-wal", "-shm"] {
					let mut side = path.as_os_str().to_owned();
					side.push(suffix);
					let _ = std::fs::remove_file(PathBuf::from(side));
				}
				Self::open_checked(path, config).map_err(|error| error.0)
			},
			Err(error) => Err(error.0),
		}
	}

	/// The error and whether it means the file is damaged.
	fn open_checked(path: &Path, config: &HistoryConfig) -> Result<Self, (String, bool)> {
		let fail = |error: rusqlite::Error| {
			let damaged = corrupt(&error);
			(error.to_string(), damaged)
		};
		crate::durable::create_directories(crate::durable::directory(path))
			.map_err(|error| (format!("Cannot create {}: {error}", path.display()), false))?;
		let connection = Connection::open(path).map_err(fail)?;
		// Private like the rest of the state directory.
		use std::os::unix::fs::PermissionsExt;
		let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
		connection.busy_timeout(Duration::from_secs(2)).map_err(fail)?;
		let check: String = connection
			.query_row("PRAGMA quick_check", [], |row| row.get(0))
			.map_err(fail)?;
		if check != "ok" {
			return Err((format!("integrity check failed: {check}"), true));
		}
		let version: i32 = connection
			.query_row("PRAGMA user_version", [], |row| row.get(0))
			.map_err(fail)?;
		if version > SCHEMA_VERSION {
			return Err((
				format!("it was written by a newer Pyroshine (schema {version}); update Pyroshine"),
				false,
			));
		}
		if version < 1 {
			connection
				.execute_batch(
					"BEGIN;
					 CREATE TABLE IF NOT EXISTS sessions (
						id INTEGER PRIMARY KEY AUTOINCREMENT,
						session_key TEXT NOT NULL UNIQUE,
						started_at_ms INTEGER NOT NULL,
						ended_at_ms INTEGER,
						record TEXT NOT NULL
					 );
					 CREATE INDEX IF NOT EXISTS sessions_started ON sessions(started_at_ms);
					 PRAGMA user_version = 1;
					 COMMIT;",
				)
				.map_err(fail)?;
		}
		// The timeline column is additive and keeps `user_version` 1, so an
		// older Pyroshine still opens the database and ignores the column.
		if connection.prepare("SELECT timeline FROM sessions LIMIT 0").is_err() {
			connection
				.execute_batch("ALTER TABLE sessions ADD COLUMN timeline TEXT")
				.map_err(fail)?;
		}
		let _ = connection.pragma_update(None, "journal_mode", "WAL");
		let _ = connection.pragma_update(None, "synchronous", "NORMAL");
		Ok(Self {
			connection,
			retention: Duration::from_secs(u64::from(config.retention_days) * 86_400),
			max_sessions: config.max_sessions,
		})
	}

	/// Close sessions left open by a previous run.
	fn close_interrupted(&self) -> rusqlite::Result<usize> {
		let mut statement = self
			.connection
			.prepare("SELECT session_key, record FROM sessions WHERE ended_at_ms IS NULL")?;
		let open: Vec<(String, String)> = statement
			.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
			.collect::<rusqlite::Result<_>>()?;
		for (key, record) in &open {
			let Ok(mut entry) = serde_json::from_str::<HistoryEntry>(record) else {
				continue;
			};
			let ended = entry
				.events
				.last()
				.map_or(entry.started_at_ms, |event| event.at_ms)
				.max(entry.started_at_ms);
			entry.ended_at_ms = Some(ended);
			entry.stop = Some(HistoryStop {
				reason: "interrupted".into(),
				message: "Pyroshine stopped before the session ended; its end time is the last recorded event.".into(),
				detail: None,
				hint: None,
				unexpected: true,
			});
			self.write(&Write {
				key: key.clone(),
				entry,
				play: None,
				finished: true,
			})?;
		}
		Ok(open.len())
	}

	/// Store a write. The timeline goes to its own column; a write without
	/// one keeps the stored timeline.
	fn write(&self, write: &Write) -> rusqlite::Result<()> {
		let timeline = write
			.entry
			.timeline
			.as_ref()
			.map(|timeline| serde_json::to_string(timeline).expect("timelines serialize"));
		let record = serde_json::to_string(&HistoryEntry {
			timeline: None,
			..write.entry.clone()
		})
		.expect("history entries serialize");
		self.connection.execute(
			"INSERT INTO sessions (session_key, started_at_ms, ended_at_ms, record, timeline) VALUES (?1, ?2, ?3, ?4, ?5)
			 ON CONFLICT(session_key) DO UPDATE SET ended_at_ms = excluded.ended_at_ms, record = excluded.record,
			 timeline = COALESCE(excluded.timeline, timeline)",
			params![
				write.key,
				write.entry.started_at_ms as i64,
				write.entry.ended_at_ms.map(|at| at as i64),
				record,
				timeline
			],
		)?;
		// The session itself is saved, which is what the page and the caller ask about.
		if let Some(play) = &write.play
			&& let Err(error) = play::write(&self.connection, &write.key, play)
		{
			tracing::warn!("Cannot save the play time of a session in a profile: {error}");
		}
		Ok(())
	}

	fn retain(&self, now: SystemTime) -> rusqlite::Result<()> {
		let cutoff = unix_millis(now).saturating_sub(self.retention.as_millis() as u64) as i64;
		self.connection
			.execute("DELETE FROM sessions WHERE started_at_ms < ?1", params![cutoff])?;
		self.connection.execute(
			"DELETE FROM sessions WHERE id NOT IN (SELECT id FROM sessions ORDER BY started_at_ms DESC, id DESC LIMIT ?1)",
			params![i64::from(self.max_sessions)],
		)?;
		Ok(())
	}

	/// One session, with its timeline.
	fn entry(&self, id: i64) -> rusqlite::Result<Option<HistoryEntry>> {
		self.connection
			.query_row(
				"SELECT id, record, timeline FROM sessions WHERE id = ?1",
				params![id],
				|row| {
					Ok((
						row.get::<_, i64>(0)?,
						row.get::<_, String>(1)?,
						row.get::<_, Option<String>>(2)?,
					))
				},
			)
			.optional()
			.map(|row| {
				row.and_then(|(id, record, timeline)| {
					decode(id, &record).map(|entry| HistoryEntry {
						timeline: timeline.and_then(|json| serde_json::from_str::<Vec<TimelinePoint>>(&json).ok()),
						..entry
					})
				})
			})
	}

	/// The sessions after the one with id `before` in the list, newest first. There are none after a
	/// deleted one: sessions leave from the old end, or all at once.
	fn page(&self, limit: u32, before: Option<i64>) -> rusqlite::Result<(u64, Vec<HistoryEntry>)> {
		let total: i64 = self
			.connection
			.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
		let mut statement = self.connection.prepare(
			"SELECT id, record FROM sessions
			 WHERE ?1 IS NULL OR (started_at_ms, id) < (SELECT started_at_ms, id FROM sessions WHERE id = ?1)
			 ORDER BY started_at_ms DESC, id DESC LIMIT ?2",
		)?;
		let entries = statement
			.query_map(params![before, i64::from(limit)], |row| {
				Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
			})?
			.filter_map(|row| row.ok().and_then(|(id, record)| decode(id, &record)))
			.collect();
		Ok((total.max(0) as u64, entries))
	}

	fn clear(&self) -> rusqlite::Result<()> {
		self.connection.execute("DELETE FROM sessions", [])?;
		Ok(())
	}
}

/// A stored record; unreadable ones are skipped rather than failing a page.
fn decode(id: i64, record: &str) -> Option<HistoryEntry> {
	serde_json::from_str::<HistoryEntry>(record)
		.ok()
		.map(|entry| HistoryEntry { id, ..entry })
}

type Reply<T> = oneshot::Sender<Result<T, String>>;

enum Command {
	Write(Box<Write>),
	Page {
		limit: u32,
		before: Option<i64>,
		reply: Reply<(u64, Vec<HistoryEntry>)>,
	},
	Entry {
		id: i64,
		reply: Reply<Option<HistoryEntry>>,
	},
	Clear {
		reply: Reply<()>,
	},
	PlayTimes {
		totals: Totals,
		reply: Reply<Totals>,
	},
	ForgetPlay {
		profile: String,
	},
}

struct Shared {
	/// Why history is unavailable, or the last storage failure.
	error: Mutex<Option<String>>,
	/// Whether the database opened.
	available: std::sync::atomic::AtomicBool,
	dropped: AtomicU64,
}

/// Handle to the history: recording and queries.
pub(crate) struct History {
	config: HistoryConfig,
	/// Locked until what it writes is queued, so that writes keep their order.
	recorder: Arc<Mutex<Recorder>>,
	commands: Option<mpsc::SyncSender<Command>>,
	shared: Arc<Shared>,
}

impl History {
	/// Start the writer thread on `path`. `on_saved` receives every finished
	/// session after it is stored.
	pub(crate) fn start(
		path: PathBuf,
		config: &HistoryConfig,
		on_saved: impl Fn(&HistoryEntry) + Send + 'static,
	) -> Self {
		let shared = Arc::new(Shared {
			error: Mutex::new(None),
			available: false.into(),
			dropped: AtomicU64::new(0),
		});
		if !config.enabled {
			*shared.error.lock().unwrap() = Some("Session history is turned off ([history] enabled = false).".into());
			return Self {
				config: config.clone(),
				recorder: Arc::new(Mutex::new(Recorder::new(config.record_client_address))),
				commands: None,
				shared,
			};
		}
		let (sender, receiver) = mpsc::sync_channel(QUEUE);
		let thread_shared = shared.clone();
		let thread_config = config.clone();
		let spawned = std::thread::Builder::new()
			.name("session-history".into())
			.spawn(move || writer(path, thread_config, receiver, thread_shared, on_saved));
		let commands = match spawned {
			Ok(_) => Some(sender),
			Err(error) => {
				*shared.error.lock().unwrap() = Some(format!("The history writer could not start: {error}"));
				None
			},
		};
		Self {
			config: config.clone(),
			recorder: Arc::new(Mutex::new(Recorder::new(config.record_client_address))),
			commands,
			shared,
		}
	}

	fn submit(&self, writes: Vec<Write>) {
		let Some(commands) = &self.commands else { return };
		for write in writes {
			if commands.try_send(Command::Write(Box::new(write))).is_err() {
				let dropped = self.shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
				tracing::warn!(
					dropped,
					"The session history writer is behind; a history update was dropped"
				);
			}
		}
	}

	pub(crate) fn observe(&self, snapshot: &SessionSnapshot, label: impl Fn(&str) -> Option<String>) {
		if self.commands.is_none() {
			return;
		}
		let mut recorder = self.recorder.lock().unwrap();
		self.submit(recorder.observe(snapshot, unix_millis(SystemTime::now()), label));
	}

	/// What is played from now on in the session `epoch`; for one in a profile.
	pub(crate) fn set_game(&self, epoch: u64, game: Option<Game>) {
		self.recorder.lock().unwrap().set_game(epoch, game);
	}

	pub(crate) fn observe_stats(&self, stats: &StreamStats, paused: bool) {
		if self.commands.is_some() {
			let mut recorder = self.recorder.lock().unwrap();
			recorder.observe_play(stats, paused);
			self.submit(recorder.observe_stats(stats).into_iter().collect());
		}
	}

	async fn ask<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> Result<T, ManagementError> {
		let commands = self
			.commands
			.as_ref()
			.ok_or_else(|| ManagementError::Failed(self.error().unwrap_or_default()))?;
		let (reply, response) = oneshot::channel();
		commands
			.try_send(command(reply))
			.map_err(|_| ManagementError::Failed("The session history is busy; try again.".into()))?;
		match tokio::time::timeout(QUERY_TIMEOUT, response).await {
			Ok(Ok(result)) => result.map_err(ManagementError::Failed),
			Ok(Err(_)) => Err(ManagementError::Failed(
				"The session history stopped; see the Pyroshine log.".into(),
			)),
			Err(_) => Err(ManagementError::Failed(
				"The session history did not answer in time.".into(),
			)),
		}
	}

	fn error(&self) -> Option<String> {
		self.shared.error.lock().unwrap().clone()
	}

	pub(crate) async fn page(&self, limit: u32, before: Option<i64>) -> HistoryPage {
		let limit = limit.clamp(1, 200);
		let base = HistoryPage {
			available: self.shared.available.load(Ordering::Acquire),
			error: self.error(),
			retention_days: self.config.retention_days,
			max_sessions: self.config.max_sessions,
			total: 0,
			entries: Vec::new(),
		};
		if !base.available {
			return base;
		}
		match self.ask(|reply| Command::Page { limit, before, reply }).await {
			Ok((total, entries)) => HistoryPage { total, entries, ..base },
			Err(error) => HistoryPage {
				error: Some(error.message()),
				..base
			},
		}
	}

	pub(crate) async fn entry(&self, id: i64) -> Result<HistoryEntry, ManagementError> {
		self.ask(|reply| Command::Entry { id, reply })
			.await?
			.ok_or_else(|| ManagementError::NotFound("This session is no longer in the history.".into()))
	}

	pub(crate) async fn clear(&self) -> Result<(), ManagementError> {
		self.ask(|reply| Command::Clear { reply }).await
	}

	/// How long `profiles` were played, up to now. Each comes with the time at which it was
	/// created, or 0. Without a history nothing was.
	pub(crate) async fn play_times(
		&self,
		profiles: impl IntoIterator<Item = (String, u64)>,
	) -> Result<PlayTimesSnapshot, ManagementError> {
		let periods = Periods::new(self.config.retention_days, unix_millis(SystemTime::now()));
		let mut totals = Totals::new(profiles, periods);
		if self.shared.available.load(Ordering::Acquire) {
			totals = self.ask(|reply| Command::PlayTimes { totals, reply }).await?;
			// Afterwards, so that a session that ends meanwhile does not count twice.
			let recorder = self.recorder.lock().unwrap();
			if let Some((open, play)) = recorder.open.as_ref().and_then(|open| Some((open, open.play.clone()?))) {
				totals.add(open.entry.started_at_ms, play);
			}
		}
		Ok(PlayTimesSnapshot {
			recent_days: periods.recent_days,
			days: periods.days,
			profiles: totals.play_times(),
		})
	}

	/// What to call when a profile was deleted: another one can get its id. It does not wait.
	pub(crate) fn forgetting(&self) -> impl FnOnce(&str) + Send + 'static {
		let (commands, recorder) = (self.commands.clone(), self.recorder.clone());
		move |profile| {
			let mut recorder = recorder.lock().unwrap();
			recorder.forget_play(profile);
			let forget = Command::ForgetPlay {
				profile: profile.into(),
			};
			if commands.is_some_and(|commands| commands.try_send(forget).is_err()) {
				tracing::warn!(
					profile,
					"The play time of a deleted profile stays in the session history"
				);
			}
		}
	}
}

fn unavailable<T>() -> Result<T, String> {
	Err("Session history is unavailable; see the Pyroshine log.".to_string())
}

fn writer(
	path: PathBuf,
	config: HistoryConfig,
	commands: mpsc::Receiver<Command>,
	shared: Arc<Shared>,
	on_saved: impl Fn(&HistoryEntry),
) {
	let set_error = |error: Option<String>| *shared.error.lock().unwrap() = error;
	let mut store = match Store::open(&path, &config, SystemTime::now()) {
		Ok(store) => store,
		Err(error) => {
			tracing::warn!(path = %path.display(), "Session history unavailable: {error}");
			set_error(Some(format!("Session history unavailable: {error}")));
			// Keep answering, so callers get the error instead of a timeout.
			for command in commands {
				match command {
					Command::Write(_) => {},
					Command::Page { reply, .. } => drop(reply.send(unavailable())),
					Command::Entry { reply, .. } => drop(reply.send(unavailable())),
					Command::Clear { reply } => drop(reply.send(unavailable())),
					Command::PlayTimes { reply, .. } => drop(reply.send(unavailable())),
					Command::ForgetPlay { .. } => {},
				}
			}
			return;
		},
	};
	shared.available.store(true, Ordering::Release);
	match store.close_interrupted() {
		Ok(0) => {},
		Ok(count) => tracing::info!(count, "Closed sessions that Pyroshine stopped during"),
		Err(error) => tracing::warn!("Cannot close interrupted history sessions: {error}"),
	}
	let _ = store.retain(SystemTime::now());
	let mut failing = false;
	for command in commands {
		match command {
			Command::Write(write) => {
				let result = store.write(&write).and_then(|()| store.retain(SystemTime::now()));
				match result {
					Ok(()) => {
						if failing {
							tracing::info!("Session history writes work again");
							failing = false;
							set_error(None);
						}
						if write.finished {
							// Report the stored row (with its identifier).
							let stored = store
								.connection
								.query_row(
									"SELECT id FROM sessions WHERE session_key = ?1",
									params![write.key],
									|row| row.get::<_, i64>(0),
								)
								.ok();
							// Announced without its timeline; a page never
							// carries one.
							if let Some(id) = stored {
								on_saved(&HistoryEntry {
									id,
									timeline: None,
									..write.entry.clone()
								});
							}
						}
					},
					Err(error) => {
						if !failing {
							tracing::warn!(path = %path.display(), "Cannot write the session history: {error}");
						}
						failing = true;
						set_error(Some(format!("The last session could not be saved: {error}")));
						if corrupt(&error) {
							match Store::open(&path, &config, SystemTime::now()) {
								Ok(replacement) => {
									store = replacement;
									let _ = store.write(&write);
								},
								Err(error) => tracing::warn!("Cannot recreate the session history: {error}"),
							}
						}
					},
				}
			},
			Command::Page { limit, before, reply } => {
				let _ = reply.send(store.page(limit, before).map_err(|error| error.to_string()));
			},
			Command::Entry { id, reply } => {
				let _ = reply.send(store.entry(id).map_err(|error| error.to_string()));
			},
			Command::Clear { reply } => {
				let _ = reply.send(store.clear().map_err(|error| error.to_string()));
			},
			Command::PlayTimes { mut totals, reply } => {
				let read = play::read(&store.connection, &mut totals);
				let _ = reply.send(read.map(|()| totals).map_err(|error| error.to_string()));
			},
			Command::ForgetPlay { profile } => {
				if let Err(error) = play::forget(&store.connection, &profile) {
					tracing::warn!(
						profile,
						"The play time of a deleted profile stays in the session history: {error}"
					);
				}
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use moonshine_management::dto::{
		ApplicationSummary, EncoderDetails, Finding, GpuStats, LastStop, RequestedMode, SessionProfile, StageStats,
		VideoDetails,
	};

	use super::*;

	fn details(epoch: u64, video: bool) -> SessionDetails {
		SessionDetails {
			choosing_profile: false,
			epoch,
			application: ApplicationSummary {
				id: 7,
				title: "Steam".into(),
			},
			foreground_application: None,
			steam_game: None,
			profile: None,
			capture: None,
			client_address: "192.168.1.50".into(),
			started_at_ms: 1_000,
			requested: RequestedMode {
				width: 1920,
				height: 1080,
				refresh_rate: 60,
				hdr: false,
				audio_channels: 2,
				audio_channel_mask: 3,
			},
			video: video.then(|| VideoDetails {
				codec: "hevc".into(),
				codec_label: "HEVC".into(),
				chroma: "4:2:0".into(),
				bit_depth: 10,
				dynamic_range: "HDR10".into(),
				transfer: "PQ".into(),
				primaries: "BT.2020".into(),
				matrix: "BT.2020 NCL".into(),
				range: "limited".into(),
				width: 1920,
				height: 1080,
				fps: 60,
				bitrate_bps: 20_000_000,
				packet_size: 1024,
				encrypted: true,
				minimum_fec_packets: 2,
				max_reference_frames: 1,
				pyrowave_dialect: None,
				transport: None,
				encoder: Some(EncoderDetails {
					backend: "vulkan_video".into(),
					backend_label: "Vulkan Video".into(),
					gpu: "Test GPU".into(),
				}),
			}),
			audio: None,
		}
	}

	fn snapshot(phase: SessionPhase, session: Option<SessionDetails>, stop: Option<LastStop>) -> SessionSnapshot {
		SessionSnapshot {
			phase,
			session,
			last_stop: stop,
		}
	}

	fn stop(epoch: u64) -> LastStop {
		LastStop {
			epoch,
			reason: "user_stopped".into(),
			message: "The client ended the session.".into(),
			unexpected: false,
			completed: true,
			at_ms: 90_000,
			detail: None,
			hint: None,
		}
	}

	fn stats(epoch: u64, fps: f64) -> StreamStats {
		StreamStats {
			epoch,
			at_ms: 0,
			window_ms: 1000,
			frames: fps as u64,
			fps,
			key_frames: 0,
			encoded_bitrate_bps: 10_000_000.0,
			wire_bitrate_bps: 12_000_000.0,
			transport_overhead_percent: None,
			packets: 100,
			failed_packets: 1,
			discarded_packets: 0,
			stale_frames_dropped: 2,
			samples_dropped: 0,
			stages: vec![StageStats {
				id: "encode".into(),
				label: "Encode".into(),
				avg_us: if fps > 50.0 { 2000.0 } else { 4000.0 },
				p50_us: 0.0,
				p95_us: if fps > 50.0 { 3000.0 } else { 9000.0 },
				max_us: 0.0,
			}],
			capture: None,
			findings: vec![Finding {
				id: "encoder_slow".into(),
				severity: "warning".into(),
				title: "Encoder is slow".into(),
				detail: String::new(),
				hint: None,
			}],
			gpu: Some(GpuStats {
				driver: "test".into(),
				source: "test".into(),
				busy_percent: Some(50.0),
				encoder_busy_percent: None,
				core_clock_mhz: None,
				memory_clock_mhz: None,
				temperature_c: Some(fps),
				hotspot_c: None,
				power_w: None,
				power_limit_w: None,
				vram_used_bytes: None,
				vram_total_bytes: None,
				processes: Vec::new(),
			}),
			fec: None,
			network: None,
		}
	}

	fn no_label(_: &str) -> Option<String> {
		Some("Laptop".into())
	}

	#[test]
	fn a_session_is_recorded_with_reconnects_stop_and_performance() {
		let mut recorder = Recorder::new(true);
		let writes = recorder.observe(
			&snapshot(SessionPhase::Starting, Some(details(3, false)), None),
			1_000,
			no_label,
		);
		assert_eq!(writes.len(), 1, "opening writes the row");
		assert!(!writes[0].finished);
		let writes = recorder.observe(
			&snapshot(SessionPhase::Streaming, Some(details(3, true)), None),
			2_000,
			no_label,
		);
		assert_eq!(writes[0].entry.video.as_ref().unwrap().codec, "hevc");
		assert!(writes[0].entry.video.as_ref().unwrap().hdr);
		recorder.observe_stats(&stats(3, 60.0));
		recorder.observe_stats(&stats(3, 30.0));
		recorder.observe_stats(&stats(4, 1.0)); // another epoch: ignored
		recorder.observe(
			&snapshot(SessionPhase::ClientDisconnected, Some(details(3, true)), None),
			10_000,
			no_label,
		);
		recorder.observe(
			&snapshot(SessionPhase::Reconnecting, Some(details(3, true)), None),
			20_000,
			no_label,
		);
		recorder.observe(
			&snapshot(SessionPhase::Streaming, Some(details(3, true)), None),
			21_000,
			no_label,
		);
		assert!(
			recorder
				.observe(&snapshot(SessionPhase::Stopping, None, None), 89_000, no_label)
				.is_empty()
		);
		let writes = recorder.observe(&snapshot(SessionPhase::Idle, None, Some(stop(3))), 90_500, no_label);
		assert_eq!(writes.len(), 1);
		let entry = &writes[0].entry;
		assert!(writes[0].finished);
		assert_eq!((entry.disconnects, entry.reconnects), (1, 1));
		assert_eq!(entry.ended_at_ms, Some(90_000));
		assert_eq!(entry.stop.as_ref().unwrap().reason, "user_stopped");
		assert_eq!(entry.client_label.as_deref(), Some("Laptop"));
		let kinds: Vec<_> = entry.events.iter().map(|event| event.kind.as_str()).collect();
		assert_eq!(kinds, ["disconnected", "reconnected", "stopped"]);
		let performance = entry.performance.as_ref().unwrap();
		assert_eq!(performance.windows, 2);
		assert!((performance.fps_avg - 45.0).abs() < 1e-9);
		assert_eq!(performance.fps_min, 30.0);
		assert_eq!(performance.stale_frames_dropped, 4);
		let encode = &performance.stages[0];
		assert!((encode.avg_us - (2000.0 * 60.0 + 4000.0 * 30.0) / 90.0).abs() < 1e-6);
		assert_eq!(encode.p95_max_us, 9000.0);
		assert_eq!(performance.gpu_busy_avg_percent, Some(50.0));
		assert_eq!(performance.gpu_temperature_max_c, Some(60.0));
		assert_eq!(performance.findings[0].windows, 2);
	}

	#[test]
	fn a_record_names_the_profile_and_nothing_for_the_host() {
		let mut recorder = Recorder::new(true);
		let profile = SessionProfile {
			id: "alex".into(),
			name: "Alex".into(),
		};
		let mut in_profile = details(1, false);
		in_profile.profile = Some(profile.clone());
		let started = snapshot(SessionPhase::Starting, Some(in_profile), None);
		let writes = recorder.observe(&started, 1_000, no_label);
		assert_eq!(writes[0].entry.profile, Some(profile));

		let on_host = snapshot(SessionPhase::Starting, Some(details(2, false)), None);
		let writes = recorder.observe(&on_host, 2_000, no_label);
		let entry = &writes.last().unwrap().entry;
		assert_eq!((entry.epoch, &entry.profile), (2, &None));
		assert!(!serde_json::to_string(entry).unwrap().contains("profile"));
	}

	/// The player chooses the profile in the stream, and maybe another one after a failure.
	#[test]
	fn a_record_gets_the_profile_once_it_is_chosen() {
		let mut recorder = Recorder::new(true);
		let at = |profile: Option<&str>, choosing_profile: bool| {
			let details = SessionDetails {
				choosing_profile,
				profile: profile.and_then(|profile| in_profile(1, profile).profile),
				..details(1, false)
			};
			snapshot(SessionPhase::Streaming, Some(details), None)
		};
		assert_eq!(
			recorder.observe(&at(None, true), 1_000, no_label)[0].entry.profile,
			None
		);
		assert!(recorder.observe(&at(Some("sam"), true), 2_000, no_label).is_empty());
		assert!(recorder.observe(&at(None, true), 3_000, no_label).is_empty());
		let writes = recorder.observe(&at(Some("alex"), false), 4_000, no_label);
		assert_eq!(writes[0].entry.profile.as_ref().unwrap().id, "alex");
		assert!(recorder.open.as_ref().unwrap().play.as_ref().unwrap().is_in("alex"));
		assert!(recorder.observe(&at(Some("alex"), false), 5_000, no_label).is_empty());
	}

	#[test]
	fn client_addresses_are_left_out_when_disabled() {
		let mut recorder = Recorder::new(false);
		recorder.observe(
			&snapshot(SessionPhase::Streaming, Some(details(1, true)), None),
			0,
			no_label,
		);
		let writes = recorder.observe(&snapshot(SessionPhase::Idle, None, None), 5_000, no_label);
		let entry = &writes[0].entry;
		assert_eq!(
			(entry.client_address.as_ref(), entry.client_label.as_ref()),
			(None, None)
		);
		assert_eq!(entry.stop.as_ref().unwrap().reason, "unknown");
		assert!(entry.performance.is_none(), "no statistics are invented");
	}

	#[test]
	fn a_new_epoch_closes_the_previous_session() {
		let mut recorder = Recorder::new(true);
		recorder.observe(
			&snapshot(SessionPhase::Streaming, Some(details(1, true)), None),
			0,
			no_label,
		);
		let writes = recorder.observe(
			&snapshot(SessionPhase::Starting, Some(details(2, false)), Some(stop(1))),
			0,
			no_label,
		);
		assert_eq!(writes.len(), 2);
		assert!(writes[0].finished && writes[0].entry.epoch == 1);
		assert!(!writes[1].finished && writes[1].entry.epoch == 2);
	}

	fn entry(key: u64, started: u64) -> Write {
		let mut recorder = Recorder::new(true);
		let mut session = details(key, true);
		session.started_at_ms = started;
		recorder.observe(
			&snapshot(SessionPhase::Streaming, Some(session), None),
			started,
			no_label,
		);
		let mut writes = recorder.observe(
			&snapshot(
				SessionPhase::Idle,
				None,
				Some(LastStop {
					at_ms: started + 1000,
					..stop(key)
				}),
			),
			started + 1000,
			no_label,
		);
		writes.remove(0)
	}

	#[test]
	fn the_store_keeps_pages_retention_and_interrupted_sessions() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("history.sqlite3");
		let config = HistoryConfig {
			max_sessions: 10,
			retention_days: 1,
			..Default::default()
		};
		let now = SystemTime::now();
		let now_ms = unix_millis(now);
		let store = Store::open(&path, &config, now).unwrap();
		for index in 0..12u64 {
			store.write(&entry(index, now_ms - 10_000 + index)).unwrap();
		}
		// Too old for the retention period.
		store.write(&entry(99, now_ms - 3 * 86_400_000)).unwrap();
		store.retain(now).unwrap();
		let (total, page) = store.page(5, None).unwrap();
		assert_eq!(total, 10);
		assert_eq!(page.len(), 5);
		assert_eq!(page[0].epoch, 11, "newest first");
		let (_, next) = store.page(5, Some(page[4].id)).unwrap();
		assert_eq!(next[0].epoch, 6);
		assert_eq!(store.entry(page[0].id).unwrap().unwrap().epoch, 11);

		// A session still open when the server stopped.
		let mut open = entry(50, now_ms);
		open.entry.ended_at_ms = None;
		open.entry.stop = None;
		open.finished = false;
		store.write(&open).unwrap();
		drop(store);
		let reopened = Store::open(&path, &config, now).unwrap();
		assert_eq!(reopened.close_interrupted().unwrap(), 1);
		let (_, page) = reopened.page(1, None).unwrap();
		assert_eq!(page[0].stop.as_ref().unwrap().reason, "interrupted");
		assert!(page[0].ended_at_ms.is_some());
		use std::os::unix::fs::PermissionsExt;
		assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
	}

	/// The clock can go back between sessions, so ids do not follow the order
	/// of the list.
	#[test]
	fn pages_continue_in_list_order_after_a_clock_correction() {
		let directory = tempfile::tempdir().unwrap();
		let config = HistoryConfig {
			max_sessions: 10,
			retention_days: 1,
			..Default::default()
		};
		let now = SystemTime::now();
		let start = unix_millis(now) - 10_000;
		let store = Store::open(&directory.path().join("history.sqlite3"), &config, now).unwrap();
		// The last two started at the same millisecond.
		for (key, started) in [(1, 100), (2, 300), (3, 200), (4, 200)] {
			store.write(&entry(key, start + started)).unwrap();
		}
		for limit in [1, 2, 3] {
			let mut listed = Vec::new();
			while let (_, page) = store.page(limit, listed.last().copied()).unwrap()
				&& !page.is_empty()
			{
				listed.extend(page.iter().map(|entry| entry.id));
				assert!(listed.len() <= 4, "repeated: {listed:?}");
			}
			assert_eq!(listed, [2, 4, 3, 1], "{limit} at a time");
		}

		// Sessions leave the history from its old end, so none are left after a
		// deleted one.
		let store = Store {
			max_sessions: 2,
			..store
		};
		store.retain(now).unwrap();
		assert_eq!(store.page(10, None).unwrap().1.len(), 2);
		assert_eq!(store.page(10, Some(3)).unwrap(), (2, Vec::new()));
	}

	/// The timeline is kept apart from the record: pages never carry it, one
	/// session does, a write without one keeps it, and a database from before
	/// timelines gains the column without a new schema version.
	#[test]
	fn timelines_are_stored_apart_from_pages() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("history.sqlite3");
		Connection::open(&path)
			.unwrap()
			.execute_batch(
				"CREATE TABLE sessions (
					id INTEGER PRIMARY KEY AUTOINCREMENT,
					session_key TEXT NOT NULL UNIQUE,
					started_at_ms INTEGER NOT NULL,
					ended_at_ms INTEGER,
					record TEXT NOT NULL
				 );
				 PRAGMA user_version = 1;",
			)
			.unwrap();
		let now = SystemTime::now();
		let store = Store::open(&path, &HistoryConfig::default(), now).unwrap();
		let version: i32 = store
			.connection
			.query_row("PRAGMA user_version", [], |row| row.get(0))
			.unwrap();
		assert_eq!(version, 1, "older Pyroshine versions still open the database");

		let mut write = entry(1, unix_millis(now));
		write.entry.timeline = Some(vec![TimelinePoint {
			at_ms: 2_000,
			span_ms: 1_000,
			windows: 1,
			frames: 60,
			..Default::default()
		}]);
		store.write(&write).unwrap();
		let (_, page) = store.page(10, None).unwrap();
		assert!(page[0].timeline.is_none());
		let id = page[0].id;
		assert_eq!(store.entry(id).unwrap().unwrap().timeline.unwrap()[0].frames, 60);

		// Closing an interrupted session rewrites the record without a timeline.
		write.entry.timeline = None;
		store.write(&write).unwrap();
		assert_eq!(store.entry(id).unwrap().unwrap().timeline.unwrap().len(), 1);
	}

	/// A running session is written every few minutes with its timeline and
	/// summary so far, the summary covers FEC and the client's loss, and a
	/// client that resumes in another mode is recorded.
	#[test]
	fn streaming_is_checkpointed_with_its_timeline_and_fec() {
		use moonshine_management::dto::{FecStats, TransportDetails};
		let mut recorder = Recorder::new(true);
		let mut session = details(5, true);
		session.video.as_mut().unwrap().transport = Some(TransportDetails {
			fec_mode: "auto".into(),
			fec_percentage: 0,
			fec_min_percentage: 0,
			fec_max_percentage: 20,
			pacing: Some("bitrate".into()),
			host_link_mbps: Some(2500),
			client_link_mbps: None,
		});
		recorder.observe(&snapshot(SessionPhase::Streaming, Some(session), None), 1_000, no_label);
		let mut checkpoints = Vec::new();
		for second in 1..=u64::from(CHECKPOINT_WINDOWS) * 2 {
			let protected = second < 10;
			let lost = second == 3;
			let mut window = stats(5, 60.0);
			window.at_ms = 1_000 + second * 1_000;
			window.fec = Some(FecStats {
				percent_avg: if protected { 20.0 } else { 0.0 },
				percent_max: if protected { 20 } else { 0 },
				client_reports: u64::from(lost),
				client_missing_packets: u64::from(lost) * 12,
				client_unrecoverable_blocks: u64::from(lost),
				client_worst_block_loss_percent: if lost { 35.0 } else { 0.0 },
				client_block_data_packets: u64::from(lost) * 181,
				..Default::default()
			});
			window.network = Some(NetworkStats {
				rtt_avg_ms: Some(if lost { 12.0 } else { 3.0 }),
				rtt_max_ms: Some(if lost { 40.0 } else { 5.0 }),
				socket_waits: 1,
				socket_wait_ms: 0.25,
				host_queue_drops: 0,
				idr_requests: u64::from(lost),
				reference_invalidations: 0,
				audio_underruns: u64::from(second == 100),
			});
			checkpoints.extend(recorder.observe_stats(&window));
		}
		assert_eq!(checkpoints.len(), 2);
		assert!(!checkpoints[0].finished);
		assert_eq!(
			checkpoints[0].entry.timeline.as_ref().unwrap().len(),
			CHECKPOINT_WINDOWS as usize
		);
		let performance = checkpoints[1].entry.performance.as_ref().unwrap();
		let fec = performance.fec.as_ref().unwrap();
		assert_eq!((fec.percent_max, fec.protected_ms), (20, 9_000));
		assert!((fec.percent_avg - 20.0 * 9.0 / 240.0).abs() < 1e-9);
		assert_eq!((fec.client_missing_packets, fec.client_unrecoverable_blocks), (12, 1));
		assert_eq!((fec.windows_with_loss, fec.windows_with_unrecoverable_loss), (1, 1));
		assert_eq!(fec.worst_block_loss_percent, 35.0);
		assert_eq!(fec.block_data_packets_avg, Some(181.0));
		assert_eq!(fec.at_max_ms, 9_000, "the windows at the configured 20 %");
		let network = performance.network.as_ref().unwrap();
		assert_eq!(network.rtt_max_ms, Some(40.0));
		assert!((network.rtt_avg_ms.unwrap() - (3.0 * 239.0 + 12.0) / 240.0).abs() < 1e-9);
		assert_eq!(
			(network.socket_waits, network.idr_requests, network.audio_underruns),
			(240, 1, 1)
		);
		assert!((network.socket_wait_ms - 60.0).abs() < 1e-9);
		assert_eq!(
			checkpoints[1].entry.server_version.as_deref(),
			Some(env!("CARGO_PKG_VERSION"))
		);

		let mut resumed = details(5, true);
		let video = resumed.video.as_mut().unwrap();
		(video.width, video.height) = (2560, 1440);
		recorder.observe(
			&snapshot(SessionPhase::ClientDisconnected, Some(details(5, true)), None),
			300_000,
			no_label,
		);
		let writes = recorder.observe(
			&snapshot(SessionPhase::Streaming, Some(resumed), None),
			310_000,
			no_label,
		);
		let change = writes[0]
			.entry
			.events
			.iter()
			.find(|event| event.kind == "video_changed")
			.unwrap();
		let detail = change.detail.as_deref().unwrap();
		assert!(
			detail.starts_with("1920×1080") && detail.contains("→ 2560×1440"),
			"{detail}"
		);
		assert_eq!(change.at_ms, 310_000);
	}

	fn in_profile(epoch: u64, profile: &str) -> SessionDetails {
		SessionDetails {
			profile: Some(SessionProfile {
				id: profile.into(),
				name: profile.into(),
			}),
			..details(epoch, true)
		}
	}

	/// A stored session of `minutes` in a profile.
	fn played(key: u64, profile: &str, started: u64, minutes: u64) -> Write {
		let mut write = entry(key, started);
		let mut play = Play::new(profile);
		play.add(started + minutes * 60_000, minutes * 60_000);
		write.entry.ended_at_ms = Some(started + minutes * 60_000);
		write.play = Some(play);
		write
	}

	fn play_times(store: &Store, profiles: &[&str], now_ms: u64) -> Vec<(String, u64)> {
		let profiles = profiles.iter().map(|id| (id.to_string(), 0));
		let mut totals = Totals::new(profiles, Periods::new(90, now_ms));
		play::read(&store.connection, &mut totals).unwrap();
		totals
			.play_times()
			.into_iter()
			.map(|time| (time.id, time.played_ms / 60_000))
			.collect()
	}

	#[test]
	fn only_streaming_without_a_pause_is_play() {
		let mut recorder = Recorder::new(true);
		let streaming = snapshot(SessionPhase::Streaming, Some(in_profile(1, "alex")), None);
		recorder.observe(&streaming, 1_000, no_label);
		let mut window = stats(1, 60.0);
		window.window_ms = 60_000;
		for (paused, epoch) in [(false, 1), (true, 1), (false, 2), (false, 1)] {
			window.epoch = epoch;
			recorder.observe_play(&window, paused);
		}
		// Its client is away: there are no windows.
		let away = snapshot(SessionPhase::ClientDisconnected, Some(in_profile(1, "alex")), None);
		let writes = recorder.observe(&away, 500_000, no_label);
		let stored = |write: &Write| {
			let directory = tempfile::tempdir().unwrap();
			let store = Store::open(
				&directory.path().join("history.sqlite3"),
				&Default::default(),
				SystemTime::now(),
			)
			.unwrap();
			store.write(write).unwrap();
			play_times(&store, &["alex"], 1_000_000)
		};
		assert_eq!(stored(&writes[0]), [], "it still runs, which the recorder knows");
		let writes = recorder.observe(&snapshot(SessionPhase::Idle, None, Some(stop(1))), 600_000, no_label);
		assert_eq!(stored(&writes[0]), [("alex".to_string(), 2)]);
	}

	#[test]
	fn a_history_without_profiles_is_stored_as_before() {
		let directory = tempfile::tempdir().unwrap();
		let store = Store::open(
			&directory.path().join("history.sqlite3"),
			&Default::default(),
			SystemTime::now(),
		)
		.unwrap();
		let schema = || -> String {
			let all = "SELECT group_concat(sql, char(10)) FROM sqlite_schema";
			store.connection.query_row(all, [], |row| row.get(0)).unwrap()
		};
		let before = schema();
		store.write(&entry(1, 1_000)).unwrap();
		play::forget(&store.connection, "alex").unwrap();
		assert_eq!(play_times(&store, &["alex"], 2_000), []);
		assert_eq!(schema(), before);

		// Pages do not tell about play times.
		store.write(&played(2, "alex", 2_000, 5)).unwrap();
		assert_ne!(schema(), before);
		let (_, page) = store.page(10, None).unwrap();
		assert_eq!(page.len(), 2);
		assert!(!serde_json::to_string(&page).unwrap().contains("play"));
	}

	/// The prereleases of 0.27 stored a profile as `console`, in the record and in the play.
	#[test]
	fn what_a_prerelease_recorded_of_a_console_is_read_as_a_profile() {
		let directory = tempfile::tempdir().unwrap();
		let now = SystemTime::now();
		let started = unix_millis(now) - 3_600_000;
		let store = Store::open(&directory.path().join("history.sqlite3"), &Default::default(), now).unwrap();
		for (key, profile) in [(1, "alex"), (2, "sam")] {
			let mut write = played(key, profile, started, 10);
			write.entry.profile = in_profile(key, profile).profile;
			store.write(&write).unwrap();
		}
		let rename = "UPDATE sessions SET record = replace(record, '\"profile\":', '\"console\":'),
			play = replace(play, '\"profile\":', '\"console\":')";
		assert_eq!(store.connection.execute(rename, []).unwrap(), 2);
		let stored: String = store
			.connection
			.query_row("SELECT record || play FROM sessions LIMIT 1", [], |row| row.get(0))
			.unwrap();
		assert!(
			stored.contains("\"console\":") && !stored.contains("\"profile\":"),
			"{stored}"
		);

		let (_, page) = store.page(10, None).unwrap();
		let mut ids: Vec<_> = page.iter().map(|entry| entry.profile.clone().unwrap().id).collect();
		ids.sort();
		assert_eq!(ids, ["alex", "sam"]);
		let times = || play_times(&store, &["alex", "sam"], unix_millis(now));
		assert_eq!(times(), [("alex".to_string(), 10), ("sam".to_string(), 10)]);
		play::forget(&store.connection, "alex").unwrap();
		assert_eq!(times(), [("sam".to_string(), 10)]);
	}

	#[test]
	fn play_times_survive_a_restart_and_go_with_their_profile() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("history.sqlite3");
		let now = SystemTime::now();
		let now_ms = unix_millis(now);
		let started = now_ms - 3_600_000;
		let store = Store::open(&path, &Default::default(), now).unwrap();
		store.write(&played(1, "alex", started, 10)).unwrap();
		store.write(&played(2, "sam", started, 20)).unwrap();
		let mut open = played(3, "alex", started, 5);
		(open.entry.ended_at_ms, open.finished) = (None, false);
		store.write(&open).unwrap();
		drop(store);

		let store = Store::open(&path, &Default::default(), now).unwrap();
		store.close_interrupted().unwrap();
		let both = ["alex", "sam"];
		let times = |store: &Store| play_times(store, &both, now_ms);
		assert_eq!(times(&store), [("alex".to_string(), 15), ("sam".to_string(), 20)]);

		// Also beside a session whose play is damaged.
		store.write(&played(4, "sam", started, 30)).unwrap();
		let damage = "UPDATE sessions SET play = '{' WHERE session_key LIKE '%-4'";
		assert_eq!(store.connection.execute(damage, []).unwrap(), 1);
		play::forget(&store.connection, "alex").unwrap();
		assert_eq!(times(&store), [("sam".to_string(), 20)]);
		assert_eq!(store.page(10, None).unwrap().0, 4, "the sessions stay");

		// What cannot be read is left out.
		let damage = "UPDATE sessions SET play = 'x' WHERE play IS NOT NULL";
		store.connection.execute(damage, []).unwrap();
		assert_eq!(times(&store), []);
	}

	#[test]
	fn a_session_is_saved_also_if_its_play_time_cannot_be() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("history.sqlite3");
		let store = Store::open(&path, &Default::default(), SystemTime::now()).unwrap();
		store.write(&played(1, "alex", 1_000, 10)).unwrap();
		let refuse = "CREATE TRIGGER full BEFORE UPDATE OF play ON sessions BEGIN SELECT RAISE(ABORT, 'full'); END";
		store.connection.execute_batch(refuse).unwrap();
		store.write(&played(2, "alex", 2_000, 10)).unwrap();
		assert_eq!(store.page(10, None).unwrap().0, 2);
		assert_eq!(play_times(&store, &["alex"], 1_000_000), [("alex".to_string(), 10)]);
	}

	#[test]
	fn a_game_of_another_session_does_not_count() {
		let mut recorder = Recorder::new(true);
		let streaming = snapshot(SessionPhase::Streaming, Some(in_profile(1, "alex")), None);
		recorder.observe(&streaming, 1_000, no_label);
		let window = StreamStats {
			window_ms: 60_000,
			..stats(1, 60.0)
		};
		let games = [(1, "Harbor Lights"), (2, "Moss & Iron")];
		for (epoch, title) in games {
			recorder.set_game(
				epoch,
				serde_json::from_value(serde_json::json!({ "app_id": epoch, "title": title })).unwrap(),
			);
			recorder.observe_play(&window, false);
		}
		let mut totals = Totals::new([("alex".to_string(), 0)], Periods::new(90, 1_000_000));
		totals.add(1_000, recorder.open.unwrap().play.unwrap());
		let played = totals.play_times().remove(0).games;
		let played: Vec<_> = played
			.iter()
			.map(|game| (game.title.as_str(), game.played_ms))
			.collect();
		assert_eq!(played, [("Harbor Lights", 120_000)]);
	}

	/// The index alone answers, so records and timelines are not read.
	#[test]
	fn play_times_come_from_their_index() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("history.sqlite3");
		let store = Store::open(&path, &Default::default(), SystemTime::now()).unwrap();
		store.write(&played(1, "alex", 1_000, 10)).unwrap();
		let plan: String = store
			.connection
			.query_row(
				&format!("EXPLAIN QUERY PLAN {}", play::FINISHED),
				params![0, 1],
				|row| row.get(3),
			)
			.unwrap();
		assert!(plan.contains("COVERING INDEX sessions_played"), "{plan}");
	}

	#[tokio::test]
	async fn play_times_include_the_session_that_runs() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("history.sqlite3");
		let history = History::start(path, &Default::default(), |_| {});
		let deadline = std::time::Instant::now() + Duration::from_secs(10);
		while !history.shared.available.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
			tokio::time::sleep(Duration::from_millis(5)).await;
		}
		let profiles = || [("alex".to_string(), 0)];
		let played = async || history.play_times(profiles()).await.unwrap().profiles;
		assert_eq!(played().await, []);

		let mut session = in_profile(1, "alex");
		session.started_at_ms = unix_millis(SystemTime::now());
		history.observe(&snapshot(SessionPhase::Streaming, Some(session), None), no_label);
		let mut window = stats(1, 60.0);
		(window.at_ms, window.window_ms) = (unix_millis(SystemTime::now()), 120_000);
		history.observe_stats(&window, false);
		let running = played().await;
		assert_eq!(running[0].played_ms, 120_000);
		// It counts once, also after it was stored.
		history.observe(&snapshot(SessionPhase::Idle, None, None), no_label);
		assert_eq!(played().await, running);

		history.forgetting()("alex");
		assert_eq!(played().await, []);

		// Deleted after its session ended, but before that is written.
		let mut session = in_profile(2, "alex");
		session.started_at_ms = unix_millis(SystemTime::now());
		history.observe(&snapshot(SessionPhase::Streaming, Some(session), None), no_label);
		window.epoch = 2;
		history.observe_stats(&window, false);
		history.forgetting()("sam");
		assert_eq!(played().await, running, "another profile");
		history.forgetting()("alex");
		history.observe(&snapshot(SessionPhase::Idle, None, None), no_label);
		assert_eq!(played().await, []);
		assert_eq!(history.page(10, None).await.total, 2);
	}

	#[tokio::test]
	async fn without_a_history_nothing_was_played() {
		let config = HistoryConfig {
			enabled: false,
			..Default::default()
		};
		let history = History::start("/nowhere".into(), &config, |_| {});
		history.forgetting()("alex");
		let times = history.play_times([("alex".to_string(), 0)]).await.unwrap();
		assert_eq!((times.recent_days, times.days, times.profiles), (7, 30, vec![]));
	}

	#[test]
	fn a_damaged_database_is_replaced_and_kept_aside() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("history.sqlite3");
		std::fs::write(&path, b"this is not an sqlite database at all, just text....").unwrap();
		let store = Store::open(&path, &HistoryConfig::default(), SystemTime::now()).unwrap();
		store.write(&entry(1, unix_millis(SystemTime::now()))).unwrap();
		let aside: Vec<_> = std::fs::read_dir(directory.path())
			.unwrap()
			.filter_map(Result::ok)
			.filter(|entry| entry.file_name().to_string_lossy().contains("corrupt"))
			.collect();
		assert_eq!(aside.len(), 1);
	}

	#[tokio::test]
	async fn storage_failures_are_reported_without_blocking() {
		let directory = tempfile::tempdir().unwrap();
		let blocked = directory.path().join("file");
		std::fs::write(&blocked, "a file where a directory is needed").unwrap();
		let history = History::start(blocked.join("history.sqlite3"), &HistoryConfig::default(), |_| {});
		// Recording does not wait for the failed store.
		history.observe(
			&snapshot(SessionPhase::Streaming, Some(details(1, true)), None),
			no_label,
		);
		let deadline = std::time::Instant::now() + Duration::from_secs(5);
		while history.error().is_none() {
			assert!(std::time::Instant::now() < deadline);
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		let page = history.page(10, None).await;
		assert!(!page.available);
		assert!(page.error.unwrap().contains("unavailable"));
		assert!(history.entry(1).await.is_err());
	}

	#[tokio::test]
	async fn finished_sessions_are_stored_and_announced() {
		let directory = tempfile::tempdir().unwrap();
		let (sender, mut saved) = tokio::sync::mpsc::unbounded_channel();
		let history = History::start(
			directory.path().join("history.sqlite3"),
			&HistoryConfig::default(),
			move |entry| {
				let _ = sender.send(entry.clone());
			},
		);
		// Recent enough for the retention period.
		let now = unix_millis(SystemTime::now());
		let mut session = details(1, true);
		session.started_at_ms = now - 60_000;
		history.observe(&snapshot(SessionPhase::Streaming, Some(session), None), no_label);
		history.observe_stats(&stats(1, 60.0), false);
		let ended = LastStop { at_ms: now, ..stop(1) };
		history.observe(&snapshot(SessionPhase::Idle, None, Some(ended)), no_label);
		let entry = tokio::time::timeout(Duration::from_secs(5), saved.recv())
			.await
			.unwrap()
			.unwrap();
		assert!(entry.id > 0);
		let page = history.page(10, None).await;
		assert!(page.available && page.error.is_none());
		assert_eq!(page.entries[0].id, entry.id);
		assert_eq!(history.entry(entry.id).await.unwrap().performance.unwrap().windows, 1);
		history.clear().await.unwrap();
		assert_eq!(history.page(10, None).await.total, 0);
		let disabled = History::start(
			directory.path().join("other.sqlite3"),
			&HistoryConfig {
				enabled: false,
				..Default::default()
			},
			|_| {},
		);
		assert!(!disabled.page(1, None).await.available);
		assert!(!directory.path().join("other.sqlite3").exists());
	}
}
