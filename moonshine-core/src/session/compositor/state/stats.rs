//! Capture diagnostics, summarized every five seconds with `log_stats`.

use std::cell::Cell;
use std::time::{Duration, Instant};

use super::MoonshineCompositor;
use super::direct::SurfaceTreeReport;
use crate::session::compositor::capture::DirectReject;
use crate::session::compositor::gpu_timing::GpuTimer;

const WINDOW: Duration = Duration::from_secs(5);

pub(crate) struct CaptureStats {
	pub(in crate::session::compositor) enabled: bool,
	/// How the last frame was captured, logged on change.
	path: Option<&'static str>,
	pub(super) gpu_timer: GpuTimer,
	/// The last focus-window size mismatch logged as output scaling
	/// (source, window geometry, output), so each change is logged once.
	pub(super) reported_scaling: Cell<Option<[(i32, i32); 3]>>,
	/// The last `DirectReject::SurfaceTree` geometry logged, likewise.
	pub(super) reported_tree: Cell<Option<SurfaceTreeReport>>,
	window: Window,
}

/// What happened since the last summary.
struct Window {
	started: Instant,
	released_buffers: u64,
	captured: u64,
	pre_render_rejected: u64,
	stale_after_render: u64,
	direct: u64,
	composited: u64,
	late_cursor: u64,
	late_notification: u64,
	/// CPU time this thread spent waiting for composited renders to complete:
	/// total and longest.
	render_wait: Duration,
	render_wait_max: Duration,
	/// Composited captures handed over with their render fence instead of
	/// waiting for it on this thread.
	fence_handoffs: u64,
	rejections: [u64; DirectReject::COUNT],
}

impl Window {
	fn new() -> Self {
		Self {
			started: Instant::now(),
			released_buffers: 0,
			captured: 0,
			pre_render_rejected: 0,
			stale_after_render: 0,
			direct: 0,
			composited: 0,
			late_cursor: 0,
			late_notification: 0,
			render_wait: Duration::ZERO,
			render_wait_max: Duration::ZERO,
			fence_handoffs: 0,
			rejections: [0; DirectReject::COUNT],
		}
	}
}

impl CaptureStats {
	pub(super) fn new(enabled: bool) -> Self {
		Self {
			enabled,
			path: None,
			gpu_timer: GpuTimer::default(),
			reported_scaling: Cell::new(None),
			reported_tree: Cell::new(None),
			window: Window::new(),
		}
	}

	pub(super) fn record_path(&mut self, path: &'static str) {
		if self.path != Some(path) {
			tracing::debug!(capture_path = path, "Capture path changed");
			self.path = Some(path);
		}
	}

	pub(super) fn released_buffers(&mut self, count: usize) {
		self.window.released_buffers += count as u64;
	}

	/// The consumer had no credit for a capture.
	pub(super) fn rejected_before_render(&mut self) {
		self.window.pre_render_rejected += 1;
	}

	/// The consumer's epoch changed while the capture was rendered.
	pub(super) fn stale_after_render(&mut self) {
		self.window.stale_after_render += 1;
	}

	pub(super) fn exported_directly(&mut self, published: bool, late_notification: bool, late_cursor: bool) {
		self.window.captured += u64::from(published);
		self.window.direct += u64::from(published);
		self.window.late_notification += u64::from(late_notification);
		self.window.late_cursor += u64::from(late_cursor);
	}

	pub(super) fn composited(&mut self) {
		self.window.captured += 1;
		self.window.composited += 1;
	}

	/// Why a frame could not be exported directly.
	pub(super) fn direct_rejection(&mut self, reason: DirectReject) {
		self.window.rejections[reason as usize] += 1;
	}

	pub(super) fn waited_for_render(&mut self, wait: Duration) {
		self.window.render_wait += wait;
		self.window.render_wait_max = self.window.render_wait_max.max(wait);
	}

	pub(super) fn handed_over_fence(&mut self) {
		self.window.fence_handoffs += 1;
	}
}

impl MoonshineCompositor {
	/// Log the window's summary when it is complete and start the next one.
	pub(super) fn report_capture_stats(&mut self) {
		let elapsed = self.stats.window.started.elapsed();
		if !self.stats.enabled || elapsed < WINDOW {
			return;
		}
		let window = std::mem::replace(&mut self.stats.window, Window::new());
		self.report_resources(&window, elapsed);
		self.report_cadence();
		report_rejections(&window.rejections);
		self.stats.gpu_timer.reset_window();
	}

	fn report_resources(&self, window: &Window, elapsed: Duration) {
		let (allocated_pool_buffers, busy_pool_buffers) = self.buffers.usage();
		let gpu = &self.stats.gpu_timer;
		let estimated_gpu_ms = gpu
			.estimated_total_ms(window.composited)
			.filter(|_| window.captured != 0);
		tracing::info!(
			capture_path = ?self.stats.path,
			busy_pool_buffers,
			allocated_pool_buffers,
			busy_scanout_buffers = self.scanout.busy(),
			compositor_gpu_timer_supported = gpu.supported(),
			compositor_gpu_samples = gpu.samples,
			compositor_gpu_disjoint_events = gpu.disjoint,
			compositor_gpu_ms_per_composited_capture = gpu.mean_ms_per_composited_capture(),
			compositor_gpu_ms_per_captured_frame = estimated_gpu_ms.map(|ms| ms / window.captured as f64),
			compositor_gpu_ms_per_second = estimated_gpu_ms.map(|ms| ms / elapsed.as_secs_f64()),
			captured_frames = window.captured,
			pre_render_rejected = window.pre_render_rejected,
			stale_after_render = window.stale_after_render,
			direct_export_frames = window.direct,
			late_cursor_frames = window.late_cursor,
			late_notification_frames = window.late_notification,
			composited_frames = window.composited,
			capture_requested = self.frame_tx.requested(),
			capture_occupied = self.frame_tx.occupied(),
			render_fence_wait_us_per_composited_capture =
				(window.render_wait.as_micros() as u64).checked_div(window.composited),
			render_fence_wait_max_us = window.render_wait_max.as_micros() as u64,
			render_fence_handoffs = window.fence_handoffs,
			screen_dirty = self.screen_dirty,
			last_capture_age_ms = self.last_frame_sent_at.elapsed().as_millis() as u64,
			held_scanout_buffers = self.scanout.held.len(),
			scanout_buffer_map = self.scanout.indices.len(),
			retired_buffer_pools = self.buffers.retired_pools(),
			released_scanout_buffers = window.released_buffers,
			"Video capture resources"
		);
	}

	fn report_cadence(&mut self) {
		let c = self.pacing.cadence.take_summary();
		tracing::info!(
			capture_pacing = self.pacing.mode.as_str(),
			captures = c.captures,
			capture_interval_min_us = c.interval_us[0],
			capture_interval_p50_us = c.interval_us[1],
			capture_interval_p95_us = c.interval_us[2],
			capture_interval_p99_us = c.interval_us[3],
			capture_interval_max_us = c.interval_us[4],
			capture_lateness_p50_us = c.lateness_us[0],
			capture_lateness_p99_us = c.lateness_us[1],
			capture_lateness_max_us = c.lateness_us[2],
			refresh_captures = c.refresh,
			deferred_slot_captures = c.deferred,
			presentation_captures = c.presentation,
			heartbeat_captures = c.heartbeat,
			pending_captures = c.pending,
			content_age_p50_us = c.content_age_us[0],
			content_age_p99_us = c.content_age_us[1],
			content_age_max_us = c.content_age_us[2],
			latch_to_capture_p50_us = c.latch_to_capture_us[0],
			latch_to_capture_p99_us = c.latch_to_capture_us[1],
			latch_to_capture_max_us = c.latch_to_capture_us[2],
			same_slot_captures = c.same_slot,
			captures_without_new_commit = c.commits[0],
			captures_with_one_commit = c.commits[1],
			captures_with_two_commits = c.commits[2],
			captures_with_three_plus_commits = c.commits[3],
			game_surface_commits = c.source_commit_count,
			captures_without_new_game_commit = c.source_commits[0],
			captures_with_one_game_commit = c.source_commits[1],
			captures_with_two_game_commits = c.source_commits[2],
			captures_with_three_plus_game_commits = c.source_commits[3],
			game_commit_phase_p05_us = c.source_commit_phase_us[0],
			game_commit_phase_p50_us = c.source_commit_phase_us[1],
			game_commit_phase_p95_us = c.source_commit_phase_us[2],
			deferred_slots = c.deferred_slots,
			superseded_slots = c.superseded_slots,
			expired_slots = c.expired_slots,
			limited_flips = c.limited_flips,
			pending_flips = c.pending_flips,
			"Video capture cadence"
		);
	}
}

fn report_rejections(rejections: &[u64; DirectReject::COUNT]) {
	use DirectReject::*;
	let count = |reason: DirectReject| rejections[reason as usize];
	tracing::info!(
		direct_reject_forced_composition = count(ForcedComposition),
		direct_reject_auto_hdr_scaling = count(AutoHdr),
		direct_reject_cursor = count(Cursor),
		direct_reject_overlay = count(Overlay),
		direct_reject_notification = count(Notification),
		direct_reject_external_overlay = count(ExternalOverlay),
		direct_reject_dropdown = count(Dropdown),
		direct_reject_decoration = count(Decoration),
		direct_reject_scaling = count(Scaling),
		direct_reject_fractional_scale = count(FractionalScale),
		direct_reject_output_origin = count(OutputOrigin),
		direct_reject_not_opaque = count(NotOpaque),
		direct_reject_surface_tree = count(SurfaceTree),
		direct_reject_transform = count(Transform),
		direct_reject_crop = count(Crop),
		direct_reject_size = count(Size),
		direct_reject_no_surface = count(NoSurface),
		direct_reject_not_dmabuf = count(NotDmabuf),
		direct_reject_format = count(Format),
		"Video direct-export rejections"
	);
}
