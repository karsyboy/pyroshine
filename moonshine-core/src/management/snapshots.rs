//! Converts internal session and client state to management documents.

use super::telemetry::unix_millis;
use crate::healthcheck;
use crate::session::capture::portal::Consent;
use crate::session::capture::{CaptureBackend, CaptureDetails};
use crate::session::manager::SessionView;
use crate::session::status::{self, ClientPresence, ManagerStatus};
use crate::session::steam_game::{SteamGame, SteamGameState};
use crate::session::stream::audio::{AudioCodec, AudioQuality, AudioStreamContext};
use crate::session::stream::video::EncoderPreference;
use crate::session::stream::video::EncoderTable;
use crate::session::stream::video::{
	ColorPrimaries, ColorRange, EncoderBackend, NegotiatedVideoFormat, TransferFunction, VideoCodec, VideoStreamConfig,
};
use crate::state::StateError;
use moonshine_management::dto::{
	self, ApplicationSummary, AudioDetails, ClientsSnapshot, EncoderDetails, LastStop, PairedClient, PairingSnapshot,
	PendingPairing, RequestedMode, SessionDetails, SessionPhase, SessionProfile, SessionSnapshot, TransportDetails,
	VideoDetails,
};
use std::net::IpAddr;
use std::time::Instant;

use super::Management;

impl Management {
	pub(super) async fn session_snapshot(&self, manager: &ManagerStatus, client: &ClientPresence) -> SessionSnapshot {
		let phase = status::derive_phase(manager, client, Instant::now(), self.client_patience);
		let session = match phase {
			SessionPhase::Idle | SessionPhase::Stopping | SessionPhase::Error => None,
			_ => {
				let gpu = self.server.lock().unwrap().capabilities.gpu.clone();
				self.sessions.session_view().await.map(|view| {
					let profile = view.profile.clone().map(|id| self.session_profile(id));
					let video = &self.running_config.stream.video;
					SessionDetails {
						profile,
						..session_details(view, &gpu, video, &self.host.encoder_table)
					}
				})
			},
		};
		SessionSnapshot {
			phase,
			session,
			last_stop: manager.last_stop.as_ref().map(|stop| {
				let (reason, message, unexpected) = status::describe_stop(stop.reason);
				LastStop {
					epoch: stop.epoch.get(),
					reason: reason.into(),
					message: message.into(),
					unexpected: unexpected || stop.cause.as_ref().is_some_and(|cause| cause.unexpected),
					completed: stop.completed(),
					at_ms: unix_millis(stop.at),
					detail: stop.cause.as_ref().map(|cause| cause.detail.clone()),
					hint: stop.cause.as_ref().and_then(|cause| cause.hint.clone()),
				}
			}),
		}
	}

	fn session_profile(&self, id: String) -> SessionProfile {
		let record = self.profiles.registry.record(&id);
		SessionProfile {
			name: record.map_or_else(|_| id.clone(), |record| record.settings.name),
			id,
		}
	}

	pub(super) fn pending(&self, client_id: &str, approval: &str) -> Option<PendingPairing> {
		self.clients
			.pending_approval(client_id)
			.filter(|pending| pending.approval == approval)
			.map(pending_pairing)
	}

	pub(super) fn pairing(&self) -> PairingSnapshot {
		PairingSnapshot {
			enabled: self.pairing_enabled,
			requests: self
				.clients
				.pending_approvals()
				.into_iter()
				.map(pending_pairing)
				.collect(),
		}
	}

	/// The operator's name for the paired client last seen at `address`.
	pub(super) fn client_label(&self, address: &str) -> Option<String> {
		self.clients_snapshot()
			.ok()?
			.clients
			.into_iter()
			.filter(|client| client.last_address.as_deref() == Some(address))
			.max_by_key(|client| client.last_seen_ms)
			.and_then(|client| client.label)
	}

	pub(super) fn clients_snapshot(&self) -> Result<ClientsSnapshot, StateError> {
		let (clients, legacy_client_ids) = self.clients.paired_clients()?;
		let status = self.sessions.subscribe_status();
		let authorized = status.borrow().client_profile().cloned();
		Ok(ClientsSnapshot {
			clients: clients
				.into_iter()
				.map(|client| PairedClient {
					authorized_profile: authorized
						.as_ref()
						.filter(|profile| *profile.fingerprint == client.credential.fingerprint)
						.map(|profile| profile.effective),
					fingerprint: client.credential.fingerprint,
					client_ids: client.credential.client_ids,
					label: client.credential.label,
					paired_at_ms: client.credential.paired_at.map(|seconds| seconds.saturating_mul(1000)),
					last_seen_ms: client.last_seen.map(|(time, _)| unix_millis(time)),
					last_address: client.last_seen.map(|(_, address)| display_address(address)),
					permissions: client.credential.permissions,
					settings: client.credential.settings,
					legacy_moonlight_tvos_workaround: self
						.running_config
						.stream
						.control
						.gamepad
						.moonlight_tvos_workaround,
				})
				.collect(),
			legacy_client_ids,
		})
	}
}

fn display_address(address: IpAddr) -> String {
	address.to_canonical().to_string()
}

fn pending_pairing(pending: crate::clients::PendingApproval) -> PendingPairing {
	PendingPairing {
		client_id: pending.client_id,
		name: pending.name,
		request: pending.approval,
		requester: display_address(pending.requester),
		fingerprint: pending.fingerprint,
		received_at_ms: unix_millis(pending.received_at),
		approval_expires_in_ms: pending
			.approval_deadline
			.saturating_duration_since(tokio::time::Instant::now())
			.as_millis() as u64,
		approved: pending.approved,
	}
}

fn capture_details(capture: CaptureDetails) -> dto::CaptureDetails {
	let details = dto::CaptureDetails {
		mode: "game".into(),
		mode_label: "Game Mode".into(),
		backend: CaptureBackend::Isolated.as_str().into(),
		render_node: capture.render_node.display().to_string(),
		dynamic_range: if capture.hdr { "HDR" } else { "SDR" }.into(),
		output: None,
		desktop: None,
		current_desktop: None,
		input: None,
		consent: None,
	};
	let Some(ready) = capture.desktop else {
		return details;
	};
	dto::CaptureDetails {
		mode: "desktop".into(),
		mode_label: "Desktop Mode".into(),
		backend: CaptureBackend::Desktop.as_str().into(),
		output: Some(dto::CapturedOutputDetails {
			width: ready.output.width,
			height: ready.output.height,
			refresh_millihertz: ready.output.refresh_millihertz,
		}),
		desktop: Some(ready.desktop.kind.as_str().into()),
		current_desktop: Some(ready.desktop.current_desktop),
		input: Some(ready.input.into()),
		consent: Some(
			match ready.consent {
				Consent::Restored => "restored",
				Consent::Requested => "requested",
			}
			.into(),
		),
		..details
	}
}

fn steam_game_details(game: SteamGame) -> dto::SteamGameDetails {
	dto::SteamGameDetails {
		app_id: game.app_id,
		state: match game.state {
			SteamGameState::Launching => dto::SteamGameState::Launching,
			SteamGameState::Updating => dto::SteamGameState::Updating,
			SteamGameState::Running => dto::SteamGameState::Running,
			SteamGameState::Exited => dto::SteamGameState::Exited,
		},
		since_ms: unix_millis(game.since),
	}
}

fn session_details(
	view: SessionView,
	gpu: &str,
	video_config: &VideoStreamConfig,
	encoder_table: &EncoderTable,
) -> SessionDetails {
	let desktop = view.capture.as_ref().is_some_and(|capture| capture.desktop.is_some());
	let desktop_video = view.desktop_video.as_ref();
	let (video, audio) = match view.streams {
		Some((video, audio)) => (Some(video), Some(audio)),
		None => (None, None),
	};
	SessionDetails {
		epoch: view.epoch.get(),
		application: ApplicationSummary {
			id: view.application_id,
			title: view.application_title,
		},
		foreground_application: view
			.foreground_application
			.map(|application| dto::ForegroundApplication {
				title: application.title,
			}),
		steam_game: view.steam_game.map(steam_game_details),
		profile: None,
		choosing_profile: view.choosing,
		capture: view.capture.map(capture_details),
		client_address: display_address(view.client_ip),
		started_at_ms: unix_millis(view.started_at),
		requested: RequestedMode {
			width: view.resolution.0,
			height: view.resolution.1,
			refresh_rate: view.refresh_rate,
			hdr: view.hdr,
			audio_channels: view.audio_channels as u8,
			audio_channel_mask: view.audio_channel_mask,
		},
		video: video.map(|video| {
			let format = video.format;
			VideoDetails {
				codec: match format.codec {
					VideoCodec::H264 => "h264",
					VideoCodec::Hevc => "hevc",
					VideoCodec::Av1 => "av1",
					VideoCodec::PyroWave => "pyrowave",
				}
				.into(),
				codec_label: format.codec.to_string(),
				chroma: if video.packed_chroma {
					"4:4:4 (packed)".into()
				} else {
					format.chroma.to_string()
				},
				bit_depth: format.bit_depth.bits(),
				dynamic_range: match format.transfer {
					TransferFunction::Srgb | TransferFunction::Bt709 => "SDR",
					TransferFunction::Pq => "HDR10",
					TransferFunction::Hlg => "HLG",
				}
				.into(),
				transfer: match format.transfer {
					TransferFunction::Srgb => "sRGB",
					TransferFunction::Bt709 => "BT.709",
					TransferFunction::Pq => "PQ",
					TransferFunction::Hlg => "HLG",
				}
				.into(),
				primaries: match format.primaries {
					ColorPrimaries::Bt709 => "BT.709",
					ColorPrimaries::Bt2020 => "BT.2020",
				}
				.into(),
				matrix: format.matrix.label().into(),
				range: match format.range {
					ColorRange::Limited => "limited",
					ColorRange::Full => "full",
				}
				.into(),
				width: video.width,
				height: video.height,
				fps: video.fps,
				bitrate_bps: video.bitrate as u64,
				packet_size: video.packet_size as u32,
				encrypted: video.encrypt_video,
				minimum_fec_packets: video.minimum_fec_packets,
				max_reference_frames: video.max_reference_frames,
				encoder: session_encoder_details(
					(encoder_table, video_config.encoder),
					format,
					gpu,
					desktop,
					desktop_video,
					video.packed_chroma,
				),
				pyrowave_dialect: video.pyrowave_dialect.map(|dialect| {
					match dialect {
						crate::session::stream::video::pyrowave_protocol::PyroWaveDialect::RecordFramed => {
							"record_framed"
						},
						crate::session::stream::video::pyrowave_protocol::PyroWaveDialect::Foundation => "foundation",
					}
					.into()
				}),
				transport: Some(transport_details(&video, video_config)),
			}
		}),
		audio: audio.map(audio_details),
	}
}

fn transport_details(
	video: &crate::session::stream::video::VideoStreamContext,
	video_config: &VideoStreamConfig,
) -> TransportDetails {
	use crate::session::stream::video::transport::fec::FecMode;
	let fec = video_config.fec(video);
	let known = |mbps: u64| (mbps > 0).then_some(mbps);
	TransportDetails {
		fec_mode: match fec.mode {
			FecMode::Off => "off",
			FecMode::Fixed => "fixed",
			FecMode::Auto => "auto",
		}
		.into(),
		fec_percentage: fec.percentage,
		fec_min_percentage: fec.min,
		fec_max_percentage: fec.max,
		pacing: (video.format.codec == VideoCodec::PyroWave).then(|| {
			match (video.measured_pace_mbps, video.pacing_link_mbps) {
				(1.., _) => "measured".into(),
				(0, 1..) => "link".into(),
				(0, 0) => "bitrate".into(),
			}
		}),
		host_link_mbps: known(video.link_mbps),
		client_link_mbps: known(video.client_link_mbps),
	}
}

/// Session reporting must never borrow the Game Mode probe for Desktop Mode.
/// If a desktop profile is absent from its completed probe, leave the
/// encoder unknown rather than guessing another GPU or backend.
fn session_encoder_details(
	game: (&EncoderTable, EncoderPreference),
	format: NegotiatedVideoFormat,
	gpu: &str,
	desktop: bool,
	desktop_video: Option<&crate::session::capture::portal::DesktopVideoCapabilities>,
	packed_chroma: bool,
) -> Option<EncoderDetails> {
	let gpu = if desktop { desktop_video?.gpu_name.as_str() } else { gpu };
	if format.codec == VideoCodec::PyroWave {
		return Some(EncoderDetails {
			backend: "pyrowave".into(),
			backend_label: "PyroWave (Vulkan compute)".into(),
			gpu: gpu.into(),
		});
	}
	let backend = if desktop {
		desktop_video?.encoder_table.get(healthcheck::profile_bit(format)?)?
	} else if packed_chroma {
		EncoderBackend::Nvenc
	} else {
		conventional_backend(game.0, game.1, format)
	};
	Some(EncoderDetails {
		backend: match backend {
			EncoderBackend::Vulkan => "vulkan_video",
			EncoderBackend::Vaapi => "vaapi",
			EncoderBackend::Nvenc => "nvenc",
		}
		.into(),
		backend_label: backend.label().into(),
		gpu: gpu.into(),
	})
}

/// The backend the pipeline encodes a conventional format with: the startup
/// probe's choice, or for a profile the table lacks (callers that never
/// probed) the preference's first candidate, which the pipeline tries first.
fn conventional_backend(
	encoder_table: &EncoderTable,
	preference: EncoderPreference,
	format: NegotiatedVideoFormat,
) -> EncoderBackend {
	healthcheck::profile_bit(format)
		.and_then(|bit| encoder_table.get(bit))
		.unwrap_or(preference.candidates()[0])
}

fn audio_details(audio: AudioStreamContext) -> AudioDetails {
	AudioDetails {
		channels: audio.audio_config.channels as u8,
		channel_mask: audio.audio_config.channel_mask,
		high_quality: audio.audio_config.high_quality,
		opus_bitrate_bps: audio.encoded_bitrate(),
		packet_duration_ms: (audio.packet_us() + 500) / 1000,
		encrypted: audio.encrypt_audio,
		quality: Some(
			match audio.audio_config.quality {
				AudioQuality::Standard => "standard",
				AudioQuality::High => "high",
				AudioQuality::Maximum => "maximum",
			}
			.into(),
		),
		opus_streams: audio.audio_config.stream_config.streams,
		opus_coupled_streams: audio.audio_config.stream_config.coupled_streams,
		sample_rate_hz: audio.sample_rate_hz(),
		codec: Some(
			match audio.codec {
				AudioCodec::Opus => "opus",
				AudioCodec::Pcm(_) => "pcm",
				AudioCodec::Dolby { codec, .. } => match codec {
					crate::session::stream::audio::dolby::DolbyCodec::Ac3 => "ac3",
					crate::session::stream::audio::dolby::DolbyCodec::Eac3 => "eac3",
				},
			}
			.into(),
		),
	}
}

#[cfg(test)]
mod audio_details_tests {
	use super::*;
	use crate::session::stream::audio::{AudioChannels, AudioConfig};

	/// The dashboard reports the level, the Opus layout and the
	/// bitrate the encoder actually uses.
	#[test]
	fn audio_details_report_quality_layout_and_encoded_bitrate() {
		let config = AudioConfig::from_channels(AudioChannels::Stereo, 0x3, false).with_quality(AudioQuality::Maximum);
		let stereo = audio_details(AudioStreamContext {
			packet_duration_ms: 5,
			qos: false,
			audio_config: config,
			encrypt_audio: true,
			listening: Default::default(),
			sound_on_pc: false,
			..Default::default()
		});
		assert_eq!(stereo.quality.as_deref(), Some("maximum"));
		assert!(!stereo.high_quality);
		assert_eq!(stereo.opus_bitrate_bps, 512_000);
		assert_eq!((stereo.opus_streams, stereo.opus_coupled_streams), (1, 1));
		assert_eq!(stereo.sample_rate_hz, 48_000);
		assert!(stereo.encrypted);

		// High-quality 7.1 (2048 kbit/s) is capped by the 10 ms packet size.
		let surround = audio_details(AudioStreamContext {
			packet_duration_ms: 10,
			qos: false,
			audio_config: AudioConfig::from_channels(AudioChannels::Surround71, 0x63f, true),
			encrypt_audio: false,
			listening: Default::default(),
			sound_on_pc: false,
			..Default::default()
		});
		assert_eq!(surround.quality.as_deref(), Some("standard"));
		assert!(surround.high_quality);
		assert_eq!(surround.opus_bitrate_bps, 1_088_000);
		assert_eq!((surround.opus_streams, surround.opus_coupled_streams), (8, 0));
		assert_eq!(surround.codec.as_deref(), Some("opus"));

		let lossless = audio_details(AudioStreamContext {
			packet_duration_ms: 5,
			codec: AudioCodec::Pcm(crate::session::stream::audio::pcm::PcmFraming::Frames),
			..Default::default()
		});
		assert_eq!(
			(lossless.codec.as_deref(), lossless.opus_bitrate_bps),
			(Some("pcm"), 1_536_000)
		);
		assert_eq!(lossless.packet_duration_ms, 6, "300 samples, rounded");
	}
}

#[cfg(test)]
mod encoder_backend_tests {
	use super::*;
	use crate::session::stream::video::EncoderPreference;

	#[test]
	fn desktop_encoder_reporting_uses_only_the_desktop_probe() {
		let h264 = NegotiatedVideoFormat::default();
		let bit = healthcheck::profile_bit(h264).unwrap();
		let mut table = EncoderTable::default();
		table.insert(bit, EncoderBackend::Nvenc);
		let game = (&table, EncoderPreference::Nvenc);
		let mut desktop = crate::session::capture::portal::DesktopVideoCapabilities {
			supported_codecs: bit,
			gpu_name: "Intel P630".into(),
			encoder: EncoderPreference::Auto,
			encoder_table: Default::default(),
		};
		assert!(session_encoder_details(game, h264, "NVIDIA", true, None, false).is_none());
		assert!(session_encoder_details(game, h264, "NVIDIA", true, Some(&desktop), false).is_none());
		desktop.encoder_table.insert(bit, EncoderBackend::Vaapi);
		let result = session_encoder_details(game, h264, "NVIDIA", true, Some(&desktop), false).unwrap();
		assert_eq!(result.gpu, "Intel P630");
		assert_eq!(result.backend, "vaapi");
		let game = session_encoder_details(game, h264, "NVIDIA", false, None, false).unwrap();
		assert_eq!(game.gpu, "NVIDIA");
		assert_eq!(game.backend, "nvenc");
	}

	#[test]
	fn reports_the_startup_backend_of_the_profile() {
		let h264 = NegotiatedVideoFormat::default();
		let mut table = EncoderTable::default();
		// Without a probe the pipeline takes the preference's first backend.
		assert_eq!(
			conventional_backend(&table, EncoderPreference::Vaapi, h264),
			EncoderBackend::Vaapi
		);
		table.insert(healthcheck::profile_bit(h264).unwrap(), EncoderBackend::Nvenc);
		assert_eq!(
			conventional_backend(&table, EncoderPreference::Vaapi, h264),
			EncoderBackend::Nvenc
		);
	}
}
