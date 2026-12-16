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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn gpu_report_ignores_cpu_and_memory_and_requires_all_stages() {
		let mut timings = GpuTimings::default();
		for msg in [
			"submit: 100.000 ms per frame",
			"Memory Heap 0 (DEVICE): MaxSize 12.0 MiB",
			"DWT: NaN ms per frame",
			"DWT: -1 ms per frame",
		] {
			timings.record(msg);
		}
		assert!(timings.total().is_none());
		for tag in ["DWT", "Analyze", "Resolve", "Packing"] {
			timings.record(&format!("{tag}: 0.100 ms per frame"));
		}
		assert!(
			(timings.total().unwrap() - 0.4).abs() < 1e-9,
			"fused encoder omits separate Quant and scale stages"
		);
		for tag in ["Quant", "scale"] {
			timings.record(&format!("{tag}: 0.100 ms per frame"));
		}
		assert!((timings.total().unwrap() - 0.6).abs() < 1e-9);
		assert!(timings.readback.is_none(), "older libraries do not time the readback");
		timings.record("Readback: 0.250 ms per frame");
		assert_eq!(timings.readback, Some(0.25));
		assert!(
			(timings.total().unwrap() - 0.6).abs() < 1e-9,
			"readback stays out of the shader-stage sum"
		);
	}
}
