//! Conversion timing summary for `log_stats`.

/// Five-second conversion summary for `log_stats`.
#[derive(Default)]
pub(crate) struct ConvertWindow {
	started: Option<std::time::Instant>,
	frames: u64,
	gpu_ns: u64,
	gpu_samples: u64,
	late_layer_frames: u64,
}

impl ConvertWindow {
	pub(crate) fn record(&mut self, gpu_ns: Option<u64>, layered: bool) {
		self.frames += 1;
		if let Some(ns) = gpu_ns {
			self.gpu_ns += ns;
			self.gpu_samples += 1;
		}
		self.late_layer_frames += u64::from(layered);
	}

	pub(crate) fn maybe_log(&mut self, async_compute: bool) {
		let started = *self.started.get_or_insert_with(std::time::Instant::now);
		if started.elapsed() < std::time::Duration::from_secs(5) {
			return;
		}
		tracing::info!(
			async_compute,
			converted_frames = self.frames,
			convert_gpu_us = (self.gpu_samples != 0).then_some(self.gpu_ns as f64 / self.gpu_samples as f64 / 1e3),
			late_layer_frames = self.late_layer_frames,
			"Video conversion summary"
		);
		*self = Self {
			started: Some(std::time::Instant::now()),
			..Self::default()
		};
	}
}
