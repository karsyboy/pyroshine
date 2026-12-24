//! Optional nonblocking GLES timer queries. Results are polled on refresh ticks;
//! unavailable/disjoint queries are never turned into a CPU wait.
//!
//! Sampling runs on one in every [`SAMPLE_STRIDE`] composited captures so
//! diagnostic timing does not issue an extra `eglMakeCurrent` + `glFlush()`
//! command-buffer submission on every frame.
use smithay::backend::renderer::gles::GlesRenderer;
use std::ffi::CStr;

/// Measure one composited capture out of every `SAMPLE_STRIDE` (~19 samples per
/// 5 s window at 60 FPS, while eliminating ~94% of trailing `glFlush()` submits).
const SAMPLE_STRIDE: u64 = 16;

#[derive(Default)]
pub(super) struct GpuTimer {
	initialized: bool,
	supported: bool,
	queries: [u32; 4],
	pending: [bool; 4],
	active: Option<usize>,
	frame_counter: u64,
	pub samples: u64,
	pub nanoseconds: u64,
	pub disjoint: u64,
}
impl GpuTimer {
	pub fn poll(&mut self, renderer: &mut GlesRenderer) {
		let _ = renderer.with_context(|gl| unsafe {
			if !self.initialized {
				self.initialized = true;
				let extensions = gl.GetString(0x1F03); // GL_EXTENSIONS (GLES)
				self.supported = !extensions.is_null()
					&& CStr::from_ptr(extensions.cast())
						.to_bytes()
						.split(|c| *c == b' ')
						.any(|s| s == b"GL_EXT_disjoint_timer_query")
					&& gl.GenQueriesEXT.is_loaded()
					&& gl.BeginQueryEXT.is_loaded()
					&& gl.EndQueryEXT.is_loaded()
					&& gl.GetQueryObjectuivEXT.is_loaded()
					&& gl.GetQueryObjectui64vEXT.is_loaded()
					&& gl.GetQueryivEXT.is_loaded();
				if self.supported {
					gl.GenQueriesEXT(4, self.queries.as_mut_ptr());
				}
			}
			if !self.supported {
				return;
			}
			let mut disjoint = 0;
			gl.GetIntegerv(0x8FBB, &mut disjoint); // GL_GPU_DISJOINT_EXT
			if disjoint != 0 {
				self.disjoint += 1;
			}
			for i in 0..4 {
				if !self.pending[i] {
					continue;
				}
				let mut available = 0;
				gl.GetQueryObjectuivEXT(self.queries[i], 0x8867, &mut available); // QUERY_RESULT_AVAILABLE
				if available == 0 {
					// Discard all pending measurements on a disjoint event, including
					// unfinished ones. Query objects can be reused without reading.
					if disjoint != 0 {
						self.pending[i] = false;
					}
					continue;
				}
				self.pending[i] = false;
				if disjoint == 0 {
					let mut ns = 0;
					gl.GetQueryObjectui64vEXT(self.queries[i], 0x8866, &mut ns); // QUERY_RESULT
					self.nanoseconds = self.nanoseconds.saturating_add(ns);
					self.samples += 1;
				}
			}
		});
	}
	fn should_sample(&mut self) -> bool {
		let tick = self.frame_counter;
		self.frame_counter = self.frame_counter.wrapping_add(1);
		tick.is_multiple_of(SAMPLE_STRIDE)
	}
	pub fn begin(&mut self, renderer: &mut GlesRenderer) {
		if !self.initialized {
			self.poll(renderer);
		}
		if !self.supported || self.active.is_some() || !self.should_sample() {
			return;
		}
		let Some(index) = self.pending.iter().position(|p| !p) else {
			return;
		};
		let _ = renderer.with_context(|gl| unsafe {
			gl.BeginQueryEXT(0x88BF, self.queries[index]);
			self.active = Some(index);
		});
	}
	pub fn end(&mut self, renderer: &mut GlesRenderer) {
		let Some(index) = self.active.take() else {
			return;
		};
		let _ = renderer.with_context(|gl| unsafe {
			gl.EndQueryEXT(0x88BF);
			// Smithay flushed its render fence before EndQuery. Flush this trailing
			// query too, including the last frame before a static-screen skip.
			gl.Flush();
			self.pending[index] = true;
		});
	}
	pub fn has_pending(&self) -> bool {
		self.pending.iter().any(|p| *p)
	}
	pub fn supported(&self) -> bool {
		self.supported
	}
	/// Mean measured composition GPU time per sampled composited capture, in ms.
	pub fn mean_ms_per_composited_capture(&self) -> Option<f64> {
		(self.samples != 0).then_some(self.nanoseconds as f64 / self.samples as f64 / 1e6)
	}
	/// Estimated total composition GPU time across `composited_frames` in this
	/// window, in ms. Returns `Some(0.0)` when no frames were composited.
	pub fn estimated_total_ms(&self, composited_frames: u64) -> Option<f64> {
		if composited_frames == 0 {
			return Some(0.0);
		}
		self.mean_ms_per_composited_capture()
			.map(|mean_ms| mean_ms * composited_frames as f64)
	}
	pub fn reset_window(&mut self) {
		self.samples = 0;
		self.nanoseconds = 0;
		self.disjoint = 0;
	}
	pub fn destroy(&mut self, renderer: &mut GlesRenderer) {
		if self.supported {
			let _ = renderer.with_context(|gl| unsafe {
				gl.DeleteQueriesEXT(4, self.queries.as_ptr());
			});
			self.supported = false;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn timer_samples_first_frame_and_every_stride() {
		let mut timer = GpuTimer::default();
		let sampled: Vec<u64> = (0..SAMPLE_STRIDE * 3).filter(|_| timer.should_sample()).collect();
		assert_eq!(sampled, vec![0, SAMPLE_STRIDE, SAMPLE_STRIDE * 2]);
	}

	#[test]
	fn estimated_total_ms_scales_sampled_mean_across_composited_frames() {
		let mut timer = GpuTimer::default();
		assert_eq!(timer.estimated_total_ms(0), Some(0.0));
		assert_eq!(timer.estimated_total_ms(10), None);
		timer.samples = 2;
		timer.nanoseconds = 500_000; // 0.25 ms mean
		assert!((timer.mean_ms_per_composited_capture().unwrap() - 0.25).abs() < 1e-9);
		assert!((timer.estimated_total_ms(100).unwrap() - 25.0).abs() < 1e-9);
	}
}
