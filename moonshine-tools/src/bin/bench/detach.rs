//! What the host still does while no client receives media (`--detach-seconds`).

use std::time::{Duration, Instant};

use moonshine_core::session::manager::SessionManager;
use moonshine_core::session::stream::audio::AudioStreamContext;
use moonshine_core::session::stream::video::{FrameStats, VideoStreamContext};
use moonshine_core::session::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};
use tokio::sync::broadcast;

use super::run::VIDEO_ADDRESS;

/// CPU seconds used by this process and busy nanoseconds per DRM engine of
/// its own GPU clients (`/proc/self/fdinfo`, deduplicated by client id). The
/// application runs in its own unit and is not included.
pub(super) fn process_usage() -> (f64, std::collections::BTreeMap<String, u64>) {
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

async fn measure_window(stats_rx: &mut broadcast::Receiver<FrameStats>, window: Duration) -> Window {
	let (cpu_before, gpu_before) = process_usage();
	let started = Instant::now();
	let mut frames = 0;
	let _ = tokio::time::timeout(window, async {
		loop {
			match stats_rx.recv().await {
				Ok(_) => frames += 1,
				Err(broadcast::error::RecvError::Lagged(n)) => frames += n,
				Err(broadcast::error::RecvError::Closed) => break,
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
pub(super) async fn detach_measurement(
	session: &SessionManager,
	stats_rx: &mut broadcast::Receiver<FrameStats>,
	receiver: &tokio::net::UdpSocket,
	(video, audio): (VideoStreamContext, AudioStreamContext),
	window: Duration,
	vrr_requested: bool,
) {
	let attached = measure_window(stats_rx, window).await;
	let detached = async {
		session
			.bench_resume(
				SessionKeyData::new(RemoteInputKey::from_bytes([1; 16]), RemoteInputKeyId::new(1)),
				std::net::Ipv4Addr::LOCALHOST.into(),
				vrr_requested,
			)
			.await
			.ok()?;
		let grant = session.authorize_stream(std::net::Ipv4Addr::LOCALHOST.into()).await?;
		session.set_stream_context(&grant, video, audio, false).await.ok()?;
		// Let in-flight work drain before measuring.
		tokio::time::sleep(Duration::from_millis(500)).await;
		while stats_rx.try_recv().is_ok() {}
		let detached = measure_window(stats_rx, window).await;
		let resumed = Instant::now();
		session.start_session(&grant).await.ok()?;
		let _ = receiver.send_to(b"PING", VIDEO_ADDRESS).await;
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
