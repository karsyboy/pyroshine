//! `--matrix`: one run per resolution, frame rate and codec.

use super::run::{Workload, run_benchmark};
use super::stats::StatsSummary;
use super::{Args, boxed_error, gating_capabilities, unix_now, write_json};

struct MatrixReport {
	workload: Workload,
	status: MatrixStatus,
}

enum MatrixStatus {
	Ok(Option<StatsSummary>),
	Failed(String),
	Interrupted(Option<StatsSummary>),
}

pub(super) async fn run_matrix(args: &Args) -> Result<(), Box<dyn std::error::Error>> {
	const RESOLUTIONS: [(&str, &str); 3] = [("4k", "3840x2160"), ("1440p", "2560x1440"), ("1080p", "1920x1080")];
	const CONVENTIONAL_FPS_VALUES: [u32; 3] = [60, 120, 360];
	const PYROWAVE_FPS_VALUES: [u32; 3] = [60, 120, 144];
	const CONVENTIONAL_CODECS: [&str; 3] = ["hevc", "h264", "av1"];
	const PYROWAVE_CODECS: [&str; 1] = ["pyrowave"];
	let fps_values = if args.pyrowave_matrix {
		&PYROWAVE_FPS_VALUES
	} else {
		&CONVENTIONAL_FPS_VALUES
	};
	let codecs: &[&str] = if args.pyrowave_matrix {
		&PYROWAVE_CODECS
	} else {
		&CONVENTIONAL_CODECS
	};

	let duration = if args.duration == 0 {
		tracing::info!("Matrix mode requires a finite duration; defaulting to 8s. Pass --duration to override.");
		8
	} else {
		args.duration
	};

	let started = unix_now();
	let capabilities = gating_capabilities(args).await?;
	let mut reports = Vec::new();
	let mut records = Vec::new();
	let mut interrupted = false;

	tracing::info!("Starting Moonshine benchmark matrix");
	tracing::info!("  command:    {}", args.command.join(" "));
	tracing::info!("  duration:   {}s", duration);
	tracing::info!("  warmup:     {}s", args.warmup);
	tracing::info!("  fps:        {:?}", fps_values);
	tracing::info!("  bitrate:    {} bps", args.bitrate);
	tracing::info!("  hdr:        {}", args.hdr);

	let runs = RESOLUTIONS.into_iter().flat_map(|(label, resolution)| {
		fps_values
			.iter()
			.flat_map(move |&fps| codecs.iter().map(move |&codec| (label, resolution, fps, codec)))
	});
	for (label, resolution, fps, codec) in runs {
		tracing::info!("Starting matrix run: {label} {resolution} {fps}fps {codec}");
		let workload = Workload {
			label,
			resolution: resolution.to_string(),
			fps,
			codec: codec.to_string(),
			duration,
		};
		let (record, status) = match run_benchmark(args, &workload, capabilities.as_ref()).await {
			Ok(report) => {
				let no_frames = report.record["status"] == "no_frames";
				interrupted = report.interrupted;
				let status = if report.interrupted {
					MatrixStatus::Interrupted(report.summary)
				} else if no_frames {
					MatrixStatus::Failed("no frames were encoded".to_string())
				} else {
					MatrixStatus::Ok(report.summary)
				};
				(report.record, status)
			},
			Err(err) => {
				tracing::error!("Matrix run failed: {label} {resolution} {fps}fps {codec}: {err}");
				(workload.failed(args, &err), MatrixStatus::Failed(err.to_string()))
			},
		};
		records.push(record);
		reports.push(MatrixReport { workload, status });
		if interrupted {
			break;
		}
	}

	print_matrix_summary(&reports);
	write_json(args, capabilities.as_ref(), records, started);

	if interrupted {
		return Err(boxed_error("Matrix benchmark interrupted"));
	}

	let failures = reports
		.iter()
		.filter(|report| matches!(report.status, MatrixStatus::Failed(_)))
		.count();
	if failures > 0 {
		return Err(boxed_error(format!("{failures} matrix benchmark run(s) failed")));
	}

	Ok(())
}

fn print_matrix_summary(reports: &[MatrixReport]) {
	tracing::info!("Moonshine benchmark matrix summary");
	tracing::info!("Latency distributions (us): values are avg/p50/p95/p99/max");
	tracing::info!(
		"  {:<8} {:<10} {:>6} {:<5} {:<11} {:>7} {:>7} {:>8}  {:>24}  {:>24}  {:>24}",
		"label",
		"resolution",
		"target",
		"codec",
		"status",
		"frames",
		"actual",
		"mbps",
		"total",
		"submit",
		"enc_wait"
	);

	for report in reports {
		match &report.status {
			MatrixStatus::Ok(Some(summary)) | MatrixStatus::Interrupted(Some(summary)) => {
				let status = if matches!(&report.status, MatrixStatus::Ok(_)) {
					"ok"
				} else {
					"interrupted"
				};
				tracing::info!(
					"  {:<8} {:<10} {:>6} {:<5} {:<11} {:>7} {:>7.1} {:>8.2}  {:>24}  {:>24}  {:>24}",
					report.workload.label,
					report.workload.resolution,
					report.workload.fps,
					report.workload.codec,
					status,
					summary.count,
					summary.fps,
					summary.mbps,
					summary.total.matrix_value(),
					summary.submit.matrix_value(),
					summary.encode_wait.matrix_value(),
				);
			},
			MatrixStatus::Ok(None) | MatrixStatus::Interrupted(None) => {
				let status = if matches!(&report.status, MatrixStatus::Ok(_)) {
					"no-frames"
				} else {
					"interrupted"
				};
				tracing::info!(
					"  {:<8} {:<10} {:>6} {:<5} {:<11}",
					report.workload.label,
					report.workload.resolution,
					report.workload.fps,
					report.workload.codec,
					status
				);
			},
			MatrixStatus::Failed(err) => {
				tracing::info!(
					"  {:<8} {:<10} {:>6} {:<5} failed: {}",
					report.workload.label,
					report.workload.resolution,
					report.workload.fps,
					report.workload.codec,
					err
				);
			},
		}
	}

	tracing::info!(
		"Average pipeline breakdown (us/frame): additive stages; delta = total - accounted; queue_diag is included in enc_wait"
	);
	tracing::info!(
		"  {:<8} {:<10} {:>6} {:<5} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>10} {:>8} {:>8} {:>6}",
		"label",
		"resolution",
		"target",
		"codec",
		"ch_wait",
		"import",
		"convert",
		"submit",
		"enc_wait",
		"pkt",
		"send",
		"accounted",
		"delta",
		"queue",
		"key"
	);
	for report in reports {
		if let MatrixStatus::Ok(Some(summary)) | MatrixStatus::Interrupted(Some(summary)) = &report.status {
			tracing::info!(
				"  {:<8} {:<10} {:>6} {:<5} {:>8.0} {:>8.0} {:>8.0} {:>8.0} {:>8.0} {:>8.0} {:>8.0} {:>10.0} {:>8.0} {:>8.0} {:>6}",
				report.workload.label,
				report.workload.resolution,
				report.workload.fps,
				report.workload.codec,
				summary.avg_channel_wait_us,
				summary.avg_import_us,
				summary.avg_convert_us,
				summary.submit.avg_us,
				summary.encode_wait.avg_us,
				summary.avg_packetize_us,
				summary.avg_send_us,
				summary.avg_accounted_us(),
				summary.avg_delta_us(),
				summary.avg_consumer_queue_us,
				summary.key_frames,
			);
		}
	}
}
