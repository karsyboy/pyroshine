//! GPU timings from the encoder's performance report.

/// Exclusive codec stages reported by the pinned C API. Unknown/CPU/heap
/// records are ignored. Timestamp values describe execution intervals, while
/// encode_wait measures submission-to-readback latency, including queue wait.
#[derive(Default, Debug)]
pub(super) struct GpuTimings {
	pub(super) stages: [Option<f64>; 6],
	/// Device-to-host bitstream/metadata copy; reported by libraries that
	/// time it and kept out of the exclusive shader-stage sum.
	pub(super) readback: Option<f64>,
}

impl GpuTimings {
	pub(super) fn record(&mut self, message: &str) {
		let Some((tag, value)) = message.split_once(": ") else {
			return;
		};
		let index = ["DWT", "Quant", "Analyze", "Resolve", "Packing", "scale"]
			.iter()
			.position(|t| *t == tag);
		if index.is_none() && tag != "Readback" {
			return;
		}
		let Some(ms) = value
			.strip_suffix(" ms per frame")
			.and_then(|v| v.parse::<f64>().ok())
			.filter(|v| v.is_finite() && *v >= 0.0)
		else {
			return;
		};
		match index {
			Some(index) => self.stages[index] = Some(ms),
			None => self.readback = Some(ms),
		}
	}
	pub(super) fn total(&self) -> Option<f64> {
		// DWT, Analyze, Resolve, and Packing are always emitted; Quant and
		// scale are optional because fused encoder paths fold them into DWT.
		let base: f64 = [self.stages[0], self.stages[2], self.stages[3], self.stages[4]]
			.into_iter()
			.sum::<Option<f64>>()?;
		let optional: f64 = [self.stages[1], self.stages[5]].into_iter().flatten().sum();
		Some(base + optional)
	}
}
