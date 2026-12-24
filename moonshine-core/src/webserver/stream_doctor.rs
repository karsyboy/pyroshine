//! Stream Doctor in the native API: which stage lost the client's stream time,
//! and a lower bitrate that it may try (`session::doctor`).

use hyper::StatusCode;
use moonshine_management::dto::ClientPermissions;
use serde_json::{Value, json};

use super::Webserver;
use super::native_api::{Answer, Refusal};
use super::responses::json_response;
use super::session::LiveBitrate;
use crate::session::doctor::{Examination, STAGES, Trial, WINDOW};
use crate::session::stream::video::VideoCodec;

const REMEDY: &str = "bitrate_stepdown";
/// A trial goes no lower.
const FLOOR_KBPS: u32 = 500;

/// Why the remedy cannot be applied: a stable name and what to show.
type Reason = (&'static str, &'static str);

/// The bitrate to try: a fifth less.
fn lower_bitrate(examination: &Examination) -> Result<u32, Reason> {
	let current = examination.encoder.bitrate_kbps;
	if examination.trial.is_some() {
		return Err(("trial_active", "A lower bitrate is already being tried. Undo it first."));
	}
	if current <= FLOOR_KBPS {
		return Err(("at_minimum", "The bitrate is already as low as it goes."));
	}
	Ok((current - current / 5).max(FLOOR_KBPS))
}

/// Whether the stream still runs with what the trial set.
fn can_undo(trial: &Trial, examination: &Examination) -> bool {
	trial.applied_kbps == examination.encoder.bitrate_kbps
}

fn snapshot(examination: Option<&Examination>, permissions: ClientPermissions) -> Value {
	let mut snapshot = json!({
		"schema_version": 1,
		"session_active": examination.is_some(),
		"caller_is_owner": examination.is_some(),
		"window_seconds": WINDOW.as_secs(),
		"encoder": null,
		"host_stages": null,
		"active_trials": [],
		"eligible_remedies": [],
		"problems": [],
	});
	let Some(examination) = examination else {
		return snapshot;
	};
	let context = &examination.encoder.context;
	snapshot["encoder"] = json!({
		"backend": examination.encoder.backend,
		"codec": match context.format.codec {
			VideoCodec::H264 => "h264",
			VideoCodec::Hevc => "hevc",
			VideoCodec::Av1 => "av1",
			VideoCodec::PyroWave => "pyrowave",
		},
		"hdr": context.format.hdr,
		"width": context.width,
		"height": context.height,
		"fps": context.fps,
		"live_bitrate_kbps": examination.encoder.bitrate_kbps,
		"fec_percent": examination.fec_percent,
	});
	snapshot["problems"] = json!(examination.problems);
	let losses = &examination.losses;
	if losses.frames > 0 {
		let lost: serde_json::Map<_, _> = STAGES
			.iter()
			.zip(losses.lost_us)
			.map(|(stage, lost)| (stage.to_string(), lost.into()))
			.collect();
		snapshot["host_stages"] = json!({
			"pictures": losses.frames,
			"late_pictures": losses.late,
			"dominant_stage": losses.dominant.map(|stage| STAGES[stage]),
			"lost_us": lost,
			"pipeline_rates": examination.rates.map(|rates| {
				let [source, capture, submit, output, repeat] = rates.0;
				json!({
					"source_mhz": source,
					"capture_mhz": capture,
					"submit_mhz": submit,
					"output_mhz": output,
					"repeat_mhz": repeat,
				})
			}),
		});
	}
	if let Some(trial) = &examination.trial {
		snapshot["active_trials"] = json!([{
			"trial_id": trial.id,
			"remedy": REMEDY,
			"applied_value": trial.applied_kbps,
			"previous_value": trial.previous_kbps,
			"can_undo": can_undo(trial, examination),
		}]);
	}
	let target = match permissions.launch {
		true => lower_bitrate(examination),
		false => Err(("permission_required", "This device may not change the stream.")),
	};
	snapshot["eligible_remedies"] = json!([{
		"id": REMEDY,
		"configurable": target.is_ok(),
		"target_kbps": target.ok(),
		"reason": target.err().map(|(reason, _)| reason),
		"message": target.err().map(|(_, message)| message),
	}]);
	snapshot
}

fn not_writable(message: impl Into<String>) -> Refusal {
	Refusal::new(StatusCode::UNPROCESSABLE_ENTITY, "not_writable", message)
}

fn invalid(message: &str) -> Refusal {
	Refusal::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_value", message)
}

impl Webserver {
	/// `GET stream/doctor`.
	pub(super) async fn examine_stream(&self, client: &str, permissions: ClientPermissions) -> Answer {
		let examination = self.session_manager.examine_stream(client).await;
		Ok(json_response(
			StatusCode::OK,
			&snapshot(examination.as_ref(), permissions),
		))
	}

	/// `POST stream/doctor/apply`: try a lower bitrate, or take it back.
	pub(super) async fn apply_remedy(&self, client: &str, permissions: ClientPermissions, body: &[u8]) -> Answer {
		let request = serde_json::from_slice::<Value>(body).unwrap_or_default();
		if request["remedy"] != REMEDY {
			return Err(invalid("This PC does not know that remedy."));
		}
		if !permissions.launch {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not change the stream.",
			));
		}
		let examination = self.session_manager.examine_stream(client).await;
		let examination = examination.ok_or_else(Refusal::no_session)?;
		let current = examination.encoder.bitrate_kbps;
		let (wanted, note) = match request["action"].as_str() {
			Some("apply") => {
				let wanted = lower_bitrate(&examination).map_err(|(_, message)| not_writable(message))?;
				(wanted, Some(current))
			},
			Some("undo") => {
				let trial = examination
					.trial
					.as_ref()
					.filter(|trial| request["trial_id"] == trial.id.as_str())
					.ok_or_else(|| invalid("Nothing is being tried."))?;
				if !can_undo(trial, &examination) {
					return Err(not_writable("The bitrate was changed since, so it stays as it is."));
				}
				(trial.previous_kbps, None)
			},
			_ => return Err(invalid("The request names no action.")),
		};
		let applied = match self.apply_live_bitrate(client, wanted).await {
			Ok(LiveBitrate::Applied(kbps)) => kbps,
			Ok(LiveBitrate::Staged) => wanted,
			Err((_, message)) => return Err(not_writable(message)),
		};
		self.session_manager
			.note_trial(client, note.map(|previous| (applied, previous)))
			.await
			.map_err(|_| Refusal::no_session())?;
		self.examine_stream(client, permissions).await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::doctor::{EncoderFacts, Losses};
	use crate::session::stream::video::VideoStreamContext;
	use crate::session::stream::video::pipeline_rates::Rates;

	fn examination(bitrate_kbps: u32) -> Examination {
		Examination {
			encoder: EncoderFacts {
				backend: "vaapi",
				context: VideoStreamContext {
					width: 1920,
					height: 1080,
					fps: 60,
					..Default::default()
				},
				bitrate_kbps,
			},
			losses: Losses {
				frames: 1800,
				late: 40,
				lost_us: [0, 0, 500_000, 0, 10],
				dominant: Some(2),
			},
			fec_percent: 20,
			rates: Some(Rates([1, 2, 3, 4, 5])),
			trial: None,
			problems: vec!["sound_not_connected"],
		}
	}

	#[test]
	fn the_answer_names_the_stage_and_offers_a_lower_bitrate() {
		let mut examined = examination(20_000);
		let answer = snapshot(Some(&examined), ClientPermissions::ALL);
		assert_eq!(answer["host_stages"]["dominant_stage"], "encode");
		assert_eq!(answer["host_stages"]["lost_us"]["encode"], 500_000);
		assert_eq!(answer["host_stages"]["pipeline_rates"]["output_mhz"], 4);
		assert_eq!(
			(&answer["encoder"]["backend"], &answer["encoder"]["codec"]),
			(&json!("vaapi"), &json!("h264"))
		);
		assert_eq!(answer["eligible_remedies"][0]["target_kbps"], 16_000);
		assert_eq!(answer["problems"], json!(["sound_not_connected"]));

		examined.trial = Some(Trial {
			id: "t-1".into(),
			applied_kbps: 20_000,
			previous_kbps: 25_000,
		});
		let trying = snapshot(Some(&examined), ClientPermissions::ALL);
		assert_eq!(trying["active_trials"][0]["can_undo"], true);
		assert_eq!(trying["eligible_remedies"][0]["reason"], "trial_active");
		examined.encoder.bitrate_kbps = 30_000;
		let changed = snapshot(Some(&examined), ClientPermissions::ALL);
		assert_eq!(changed["active_trials"][0]["can_undo"], false);

		let watching = snapshot(Some(&examination(20_000)), ClientPermissions::NONE);
		assert_eq!(watching["eligible_remedies"][0]["reason"], "permission_required");
		assert_eq!(
			snapshot(Some(&examination(600)), ClientPermissions::ALL)["eligible_remedies"][0]["target_kbps"],
			500
		);
		assert_eq!(
			snapshot(Some(&examination(500)), ClientPermissions::ALL)["eligible_remedies"][0]["reason"],
			"at_minimum"
		);
		let nothing = snapshot(None, ClientPermissions::ALL);
		assert_eq!(
			(&nothing["session_active"], &nothing["encoder"]),
			(&json!(false), &Value::Null)
		);
	}
}
