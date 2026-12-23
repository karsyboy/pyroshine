//! The host's CPU and GPU load for a streaming client's overlay
//! (`GET /api/hardware-metrics`, Rubylight's `HardwareMetricsVersion` 1).
//!
//! Only the stream's own GPU is read: it runs both the game and the encoder,
//! and reading another one could wake it from runtime suspend. A reading the
//! GPU or its driver does not give is left out, never reported as zero.
//!
//! Nothing is read until a client asks, and at most once per [`INTERVAL`]; a
//! faster poll gets the last sample again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use moonshine_management::dto::GpuStats;
use serde::Serialize;
use tokio::sync::Mutex;

use crate::gpu_sensors::GpuSampler;

/// `HardwareMetricsVersion` in `/serverinfo`, and the version of a sample.
pub(crate) const VERSION: u32 = 1;

const INTERVAL: Duration = Duration::from_secs(1);
/// Clients give up on a request after two seconds.
const DEADLINE: Duration = Duration::from_millis(1500);
/// Loads are averages since the previous sample. After a longer pause (the
/// overlay was hidden) they start over instead of averaging the pause.
const STALE: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Sample {
	version: u32,
	sampled_at_unix_ms: u64,
	interval_ms: u64,
	cpu: Readings,
	gpus: Vec<Gpu>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct Gpu {
	id: i32,
	name: String,
	metrics: Readings,
}

type Readings = BTreeMap<&'static str, f64>;

/// Takes the samples; clones share the last one.
#[derive(Clone)]
pub(crate) struct HardwareMetrics {
	gpu_name: Arc<str>,
	sampler: Arc<Mutex<Sampler>>,
}

#[derive(Default)]
struct Sampler {
	/// The GPU the sensors below belong to.
	render_node: PathBuf,
	gpu: Option<GpuSampler>,
	cpu: Option<CpuTimes>,
	last: Option<(Instant, Sample)>,
}

impl HardwareMetrics {
	/// `gpu_name` is the Vulkan device name of the capture GPU.
	pub(crate) fn new(gpu_name: &str) -> Self {
		// Mesa adds the driver and chip: "AMD Radeon RX 9070 XT (RADV NAVI48)".
		let name = gpu_name.split(" (").next().unwrap_or(gpu_name);
		Self {
			gpu_name: name.into(),
			sampler: Arc::default(),
		}
	}

	/// The current sample for a stream on `render_node`; `None` when the sensors
	/// do not answer in time.
	pub(crate) async fn sample(&self, render_node: PathBuf) -> Option<Sample> {
		let name = self.gpu_name.clone();
		let sampler = self.sampler.clone();
		let sampling = async {
			let mut sampler = sampler.lock_owned().await;
			// Sensor files and NVML block. A reading that misses the deadline
			// keeps the lock, so readings never pile up.
			tokio::task::spawn_blocking(move || sampler.sample(&render_node, &name, Instant::now())).await
		};
		match tokio::time::timeout(DEADLINE, sampling).await {
			Ok(Ok(sample)) => Some(sample),
			Ok(Err(error)) => {
				tracing::warn!(%error, "Reading the hardware metrics failed");
				None
			},
			Err(_) => {
				tracing::warn!("Reading the hardware metrics took too long");
				None
			},
		}
	}
}

impl Sampler {
	fn sample(&mut self, render_node: &Path, gpu_name: &str, now: Instant) -> Sample {
		let age = self.last.as_ref().map(|(at, _)| now.duration_since(*at));
		if self.render_node != render_node || age.is_none_or(|age| age >= STALE) {
			*self = Self {
				render_node: render_node.to_owned(),
				gpu: GpuSampler::open(render_node),
				..Self::default()
			};
		} else if age.is_some_and(|age| age < INTERVAL)
			&& let Some((_, sample)) = &self.last
		{
			return sample.clone();
		}

		let cpu = CpuTimes::read();
		let load = cpu.zip(self.cpu).and_then(|(cpu, earlier)| cpu.load_since(earlier));
		self.cpu = cpu;
		let sample = Sample {
			version: VERSION,
			sampled_at_unix_ms: SystemTime::now()
				.duration_since(SystemTime::UNIX_EPOCH)
				.map_or(0, |time| time.as_millis() as u64),
			interval_ms: INTERVAL.as_millis() as u64,
			cpu: readings([("cpu_usage_percent", load)]),
			gpus: self
				.gpu
				.as_mut()
				.map(|gpu| Gpu {
					id: 0,
					name: gpu_name.to_owned(),
					metrics: gpu_readings(&gpu.sample(&[])),
				})
				.into_iter()
				.collect(),
		};
		self.last = Some((now, sample.clone()));
		sample
	}
}

fn readings<const N: usize>(values: [(&'static str, Option<f64>); N]) -> Readings {
	values
		.into_iter()
		.filter_map(|(name, value)| {
			let value = value.filter(|value| value.is_finite() && *value >= 0.0)?;
			Some((name, (value * 10.0).round() / 10.0))
		})
		.collect()
}

fn gpu_readings(stats: &GpuStats) -> Readings {
	let used = stats.vram_used_bytes.map(|bytes| bytes as f64);
	let total = stats
		.vram_total_bytes
		.filter(|bytes| *bytes > 0)
		.map(|bytes| bytes as f64);
	readings([
		("gpu_usage_percent", stats.busy_percent),
		("gpu_encoder_percent", stats.encoder_busy_percent),
		("gpu_clock_mhz", stats.core_clock_mhz),
		("gpu_memory_clock_mhz", stats.memory_clock_mhz),
		("gpu_temperature_c", stats.temperature_c),
		("gpu_hotspot_temperature_c", stats.hotspot_c),
		("gpu_power_w", stats.power_w),
		("gpu_vram_used_mb", used.map(|bytes| bytes / f64::from(1 << 20))),
		(
			"gpu_vram_usage_percent",
			used.zip(total).map(|(used, total)| used * 100.0 / total),
		),
	])
}

/// Time all CPUs spent since boot, in clock ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CpuTimes {
	idle: u64,
	total: u64,
}

impl CpuTimes {
	fn read() -> Option<Self> {
		Self::parse(&std::fs::read_to_string("/proc/stat").ok()?)
	}

	/// The `cpu` line of `/proc/stat`: user nice system idle iowait irq softirq
	/// steal, then guest times that `user` and `nice` already hold.
	fn parse(stat: &str) -> Option<Self> {
		let mut fields = stat.lines().next()?.split_whitespace();
		if fields.next()? != "cpu" {
			return None;
		}
		let times: Vec<u64> = fields.take(8).map(|field| field.parse().ok()).collect::<Option<_>>()?;
		Some(Self {
			idle: times.get(3)? + times.get(4)?,
			total: times.iter().sum(),
		})
	}

	/// Percent of the time since `earlier` that the CPUs were busy.
	fn load_since(self, earlier: Self) -> Option<f64> {
		let total = self.total.checked_sub(earlier.total).filter(|total| *total > 0)?;
		// The kernel may correct iowait downwards.
		let idle = self.idle.saturating_sub(earlier.idle).min(total);
		Some((total - idle) as f64 * 100.0 / total as f64)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn cpu_load_is_the_busy_share_since_the_previous_sample() {
		let earlier = CpuTimes::parse("cpu  100 0 100 700 100 0 0 0 50 0\ncpu0 1 2 3 4").unwrap();
		assert_eq!(earlier, CpuTimes { idle: 800, total: 1000 });
		let later = CpuTimes::parse("cpu  200 0 200 1300 300 0 0 0 90 0").unwrap();
		assert_eq!(later.load_since(earlier), Some(20.0));
		assert_eq!(earlier.load_since(earlier), None, "no time passed");
		for unreadable in ["", "intr 1 2 3", "cpu 1 2 3", "cpu a b c d e"] {
			assert_eq!(CpuTimes::parse(unreadable), None, "{unreadable:?}");
		}
	}

	/// Nightjar's parser takes these names and integral times, and shows an
	/// absent reading as unavailable.
	#[test]
	fn samples_have_rubylights_form() {
		let stats = GpuStats {
			driver: "amdgpu".into(),
			source: "sysfs".into(),
			busy_percent: Some(97.04),
			encoder_busy_percent: None,
			core_clock_mhz: None,
			memory_clock_mhz: None,
			temperature_c: None,
			hotspot_c: None,
			power_w: Some(0.0),
			power_limit_w: Some(340.0),
			vram_used_bytes: Some(3 << 30),
			vram_total_bytes: Some(12 << 30),
			processes: Vec::new(),
		};
		let sample = Sample {
			version: VERSION,
			sampled_at_unix_ms: 1_791_712_800_000,
			interval_ms: 1000,
			cpu: readings([("cpu_usage_percent", Some(41.61))]),
			gpus: vec![Gpu {
				id: 0,
				name: "GPU".into(),
				metrics: gpu_readings(&stats),
			}],
		};
		assert_eq!(
			serde_json::to_value(&sample).unwrap(),
			serde_json::json!({
				"version": 1,
				"sampled_at_unix_ms": 1_791_712_800_000_u64,
				"interval_ms": 1000,
				"cpu": {"cpu_usage_percent": 41.6},
				"gpus": [{"id": 0, "name": "GPU", "metrics": {
					"gpu_usage_percent": 97.0,
					"gpu_power_w": 0.0,
					"gpu_vram_used_mb": 3072.0,
					"gpu_vram_usage_percent": 25.0,
				}}],
			})
		);
	}

	#[test]
	fn polls_within_the_interval_share_a_sample_and_a_pause_starts_over() {
		let mut sampler = Sampler::default();
		let node = Path::new("/nonexistent/renderD128");
		let start = Instant::now();
		let first = sampler.sample(node, "GPU", start);
		assert!(first.cpu.is_empty(), "a load needs two readings");
		assert!(first.gpus.is_empty(), "no such GPU");
		assert_eq!(sampler.sample(node, "GPU", start + INTERVAL / 2), first);
		std::thread::sleep(Duration::from_millis(50));
		let second = sampler.sample(node, "GPU", start + INTERVAL);
		assert!(second.cpu.contains_key("cpu_usage_percent"));
		let resumed = sampler.sample(node, "GPU", start + INTERVAL + STALE);
		assert!(resumed.cpu.is_empty());
	}

	#[test]
	fn mesas_driver_suffix_is_dropped_from_the_name() {
		let name = |name| HardwareMetrics::new(name).gpu_name.to_string();
		assert_eq!(name("AMD Radeon RX 9070 XT (RADV NAVI48)"), "AMD Radeon RX 9070 XT");
		assert_eq!(name("Intel(R) Graphics (BMG G21)"), "Intel(R) Graphics");
		assert_eq!(name("NVIDIA GeForce RTX 3080"), "NVIDIA GeForce RTX 3080");
	}
}
