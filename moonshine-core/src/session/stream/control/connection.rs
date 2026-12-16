//! The ENet control loop: adopts, serves and detaches the authorized peer.

use super::peers::ControlPeers;
use super::{feedback::FeedbackCommand, input::InputHandler};
use crate::session::AuthorizationReceiver;
use crate::session::browser::BrowserEvent;
use crate::session::capture::frame::{Hdr10Metadata, HdrModeState};
use crate::session::keys::ActiveKeys;
use crate::session::manager::SessionShutdownReason;
use crate::session::status::ClientPresence;
use crate::session::stream::audio::AudioStartHandle;
use crate::session::stream::video::VideoStreamHandle;
use async_shutdown::ShutdownManager;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_enet::{Event, Host, Packet, PacketMode, PeerState};

use super::ControlStreamContext;
use super::browser::{BrowserControl, handle_browser_command};
use super::cipher::ControlCipher;
use super::presence::publish_presence;
use super::protocol::{ControlMessage, build_hdr_mode_payload, build_termination_payload};

/// Send an encrypted control packet to the connected peer if it exists and is connected.
/// Encrypt and send a host-originated message. Its envelope sequence number
/// is the GCM nonce counter, so it is allocated from the key's control nonce
/// sequence: it never restarts for a key that was used before (resume with the
/// same key, a new control task, or a later session reusing the key).
fn send_to_peer(
	host: &mut Host,
	peer_id: tokio_enet::PeerId,
	keys: &ActiveKeys,
	cipher: &mut ControlCipher,
	payload: &[u8],
	label: &str,
) {
	let Ok(sequence_number) = keys.material().nonces().control.reserve(1) else {
		tracing::error!("Control encryption nonce space exhausted; not sending {label}");
		return;
	};
	cipher.sync(keys);
	// `CONTROL_NONCE_END` bounds the sequence to the 32-bit envelope field.
	let sequence_number = sequence_number as u32;
	if let Ok(packet) = cipher.encrypt_host(sequence_number, payload)
		&& let Some(peer) = host.peer_mut(peer_id)
		&& peer.state() == PeerState::Connected
	{
		let _ = peer
			.send(0, Packet::new(packet, PacketMode::ReliableSequenced))
			.map_err(|e| tracing::warn!("Failed to send {label} to peer: {e}"));
	}
}

/// Build and send an HDR mode control message, then advance `sequence_number`.
fn send_hdr_state(
	host: &mut Host,
	peer_id: tokio_enet::PeerId,
	state: &HdrModeState,
	keys: &ActiveKeys,
	cipher: &mut ControlCipher,
	label: &str,
) {
	// Same values as the bitstream metadata of the frame (see
	// `Hdr10Metadata::for_stream`).
	let metadata = state
		.enabled
		.then(|| Hdr10Metadata::for_stream(state.metadata.as_ref()));
	let payload = build_hdr_mode_payload(state.enabled, metadata.as_ref());
	send_to_peer(host, peer_id, keys, cipher, &payload, label);
	tracing::debug!("Sent HDR mode ({label}) to client: enabled={}", state.enabled);
}

/// Disconnect peers of a replaced launch/resume generation.
///
/// The previous client is disconnected gracefully so a still-running Moonlight
/// instance learns that another resume took over. Unauthorized peers are
/// instead reset immediately, which frees their slot without waiting for an
/// acknowledgement they control.
async fn adopt_current_generation(
	host: &mut Host,
	peers: &mut ControlPeers,
	browser: &mut Option<BrowserControl>,
	authorization_rx: &mut AuthorizationReceiver,
	input: &mut InputHandler,
	feedback_tx: &mut mpsc::Sender<FeedbackCommand>,
	feedback_rx: &mut mpsc::Receiver<FeedbackCommand>,
) -> Result<(), ()> {
	let (generation, endpoint) = {
		let authorization = authorization_rx.borrow_and_update();
		(authorization.generation(), authorization.browser().cloned())
	};
	if generation == peers.generation() {
		return Ok(());
	}
	let had_owner = peers.active().is_some() || browser.is_some();
	if let Some(previous) = browser.take() {
		tracing::info!("Another client took over the session from the browser");
		previous
			.endpoint
			.send_event(BrowserEvent::Ended("Another device took over the stream.".to_string()));
	}
	// A browser's generation is owned by the browser from the start: the web interface
	// authenticated it, and there is no network peer to wait for.
	*browser = endpoint.and_then(BrowserControl::adopt);
	let stale_peers = peers.begin_generation(generation);
	(*feedback_tx, *feedback_rx) = mpsc::channel(10);
	if had_owner {
		input.reset().await?;
	}
	let mut disconnected = false;
	for peer_id in stale_peers {
		tracing::info!(%peer_id, "Disconnecting control peer of a replaced launch/resume generation");
		if let Some(peer) = host.peer_mut(peer_id) {
			peer.disconnect(0);
			disconnected = true;
		}
	}
	if disconnected {
		let _ = host.flush().await;
	}
	Ok(())
}

/// Detach the session from its retired active peer: release the input it
/// holds, drop feedback queued for it and stop high-bitrate traffic to its UDP
/// endpoints. The application, compositor and stream workers are retained;
/// `/resume` + ANNOUNCE/PLAY activate the next media epochs for a new peer.
///
/// Shared by a clean ENet disconnect and a liveness timeout so that client loss
/// always leaves the same resumable state. Call it only after `ControlPeers`
/// has retired the peer, so a stale peer's event can never detach its
/// replacement. An error means a session subsystem is gone and is fatal.
async fn detach_active_peer(
	input: &mut InputHandler,
	audio: &AudioStartHandle,
	video: &VideoStreamHandle,
	feedback_tx: &mut mpsc::Sender<FeedbackCommand>,
	feedback_rx: &mut mpsc::Receiver<FeedbackCommand>,
) -> Result<(), ()> {
	(*feedback_tx, *feedback_rx) = mpsc::channel(10);
	input.reset().await?;
	let paused = match audio.pause_for_reconfigure().await {
		Ok(()) => video.pause_for_reconfigure().await,
		stopped => stopped,
	};
	paused.map_err(|error| tracing::error!(%error, "Cannot detach the client"))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_control_loop(
	stream_timeout: Duration,
	mut host: Host,
	video_handle: VideoStreamHandle,
	audio_trigger: AudioStartHandle,
	context: ControlStreamContext,
	mut input_handler: InputHandler,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
	mut hdr_metadata_rx: watch::Receiver<HdrModeState>,
) {
	// The caller's `WorkerGuard` stops the session when this loop exits and
	// holds completion until the ENet host has been dropped. The loop therefore
	// ends only on session shutdown or a genuine control failure: losing the
	// client (disconnect or liveness timeout) detaches the session instead.

	// Create a channel over which we can receive feedback messages to send to the connected client.
	let (mut feedback_tx, mut feedback_rx) = mpsc::channel::<FeedbackCommand>(10);

	let mut send_hdr_mode = false;
	let mut audio_triggered = false;
	// Only the peer that authenticated the current generation is dispatched
	// to and receives feedback.
	let mut authorization_rx = context.authorization_rx.clone();
	let mut peers = ControlPeers::new(authorization_rx.borrow_and_update().generation(), stream_timeout);
	let mut browser = authorization_rx
		.borrow()
		.browser()
		.cloned()
		.and_then(BrowserControl::adopt);
	let mut presence = ClientPresence {
		generation: peers.generation(),
		..Default::default()
	};
	context.presence.send_replace(presence);
	let mut cipher = ControlCipher::from_keys(&context.keys_rx.borrow());

	while !stop_session_manager.is_shutdown_triggered() {
		if authorization_rx.has_changed().unwrap_or(false)
			&& adopt_current_generation(
				&mut host,
				&mut peers,
				&mut browser,
				&mut authorization_rx,
				&mut input_handler,
				&mut feedback_tx,
				&mut feedback_rx,
			)
			.await
			.is_err()
		{
			break;
		}
		// Reports the previous pass's outcome; every pass reaches this point,
		// including those that ended in `continue`.
		publish_presence(&context.presence, &peers, &browser, &mut presence);

		// Forward all queued feedback (bounded by the channel), so producers that
		// coalesce on a full channel catch up within one pass.
		let mut sent_outgoing = false;
		while let Ok(command) = feedback_rx.try_recv() {
			if let Some(browser) = &browser {
				browser.endpoint.send_event(BrowserEvent::Feedback(command.as_packet()));
				continue;
			}
			let Some(peer_id) = peers.active() else {
				continue;
			};
			tracing::debug!("Sending control feedback command: {command:?}");
			let payload = command.as_packet();
			let keys = context.keys_rx.borrow().clone();
			send_to_peer(&mut host, peer_id, &keys, &mut cipher, &payload, "feedback");
			sent_outgoing = true;
		}
		if sent_outgoing {
			let _ = host.flush().await;
		}

		// A browser's commands must not wait for the ENet poll. While a browser owns the session,
		// ENet only serves connections to refuse, so it is polled between commands.
		let service_timeout = if let Some(control) = browser.as_mut() {
			let (commands, left) = control.next_commands().await;
			for command in commands {
				handle_browser_command(
					command,
					&mut input_handler,
					&video_handle,
					&audio_trigger,
					&mut audio_triggered,
					&feedback_tx,
				)
				.await;
			}
			if left {
				tracing::info!("The browser left; paused media delivery and released input for resume");
				browser = None;
				if detach_active_peer(
					&mut input_handler,
					&audio_trigger,
					&video_handle,
					&mut feedback_tx,
					&mut feedback_rx,
				)
				.await
				.is_err()
				{
					break;
				}
			}
			Duration::from_millis(1)
		} else if peers.active().is_some() {
			// Feedback, authorization, HDR metadata and shutdown all wake the
			// `select!` below immediately, so ENet only needs periodic service
			// for keepalive pings (500 ms) and reliable retransmits.
			Duration::from_millis(100)
		} else {
			// No active peer to send feedback/HDR updates to; incoming UDP
			// connections still wake `recv_from` immediately.
			Duration::from_millis(250)
		};

		let event = if browser.is_some() {
			host.service(service_timeout)
				.await
				.map_err(|e| tracing::error!("Failure in enet host: {e}"))
		} else {
			// `Host::service` takes commands off the peer's queue and numbers the reliable ones
			// before it awaits the socket send; dropping it there (another `select!` arm winning
			// while the send is blocked) would lose a numbered command and stall the client's
			// reliable channel. A zero timeout runs ENet's timeouts, pings, retransmits and sends
			// to completion without reading the socket, so the raced call starts in the
			// cancel-safe `recv_from` and later sends only what a received datagram adds
			// (acknowledgements, and retransmits, which ENet spaces at least 5 s apart).
			match host.service(Duration::ZERO).await {
				Ok(None) => tokio::select! {
					biased;
					_ = stop_session_manager.wait_shutdown_triggered() => break,
					Ok(()) = authorization_rx.changed() => {
						if adopt_current_generation(
							&mut host,
							&mut peers,
							&mut browser,
							&mut authorization_rx,
							&mut input_handler,
							&mut feedback_tx,
							&mut feedback_rx,
						)
						.await
						.is_err()
						{
							break;
						}
						continue;
					},
					Some(command) = feedback_rx.recv() => {
						if let Some(peer_id) = peers.active() {
							let keys = context.keys_rx.borrow().clone();
							tracing::debug!("Sending control feedback command: {command:?}");
							let payload = command.as_packet();
							send_to_peer(&mut host, peer_id, &keys, &mut cipher, &payload, "feedback");
							while let Ok(more) = feedback_rx.try_recv() {
								tracing::debug!("Sending control feedback command: {more:?}");
								let payload = more.as_packet();
								send_to_peer(&mut host, peer_id, &keys, &mut cipher, &payload, "feedback");
							}
							let _ = host.flush().await;
						}
						continue;
					},
					Ok(()) = hdr_metadata_rx.changed(), if peers.active().is_some() => {
						if let Some(peer_id) = peers.active() {
							let state = hdr_metadata_rx.borrow_and_update().clone();
							let keys = context.keys_rx.borrow().clone();
							send_hdr_state(&mut host, peer_id, &state, &keys, &mut cipher, "metadata update");
							let _ = host.flush().await;
						}
						continue;
					},
					res = host.service(service_timeout) => {
						res.map_err(|e| tracing::error!("Failure in enet host: {e}"))
					}
				},
				ready => ready.map_err(|e| tracing::error!("Failure in enet host: {e}")),
			}
		};
		// A launch/resume may have completed while servicing; never attribute an
		// event from a replaced generation's peer to the new one.
		if authorization_rx.has_changed().unwrap_or(false)
			&& adopt_current_generation(
				&mut host,
				&mut peers,
				&mut browser,
				&mut authorization_rx,
				&mut input_handler,
				&mut feedback_tx,
				&mut feedback_rx,
			)
			.await
			.is_err()
		{
			break;
		}

		match event {
			Ok(Some(Event::Connect { peer_id, data })) => {
				let from = host.peer(peer_id).map(|peer| peer.address());
				if !peers.connect(peer_id, from, data, &authorization_rx.borrow()) {
					tracing::warn!(
						?from,
						"Rejected control connection that is not authorized for the current session"
					);
					host.disconnect_now(peer_id, 0);
				}
			},
			Ok(Some(Event::Disconnect { peer_id, .. })) => {
				// Peers of a replaced generation (or an already expired owner) were
				// already forgotten, so an old client disconnecting after resume
				// cannot detach the new epoch.
				if peers.disconnect(peer_id) {
					if detach_active_peer(
						&mut input_handler,
						&audio_trigger,
						&video_handle,
						&mut feedback_tx,
						&mut feedback_rx,
					)
					.await
					.is_err()
					{
						break;
					}
					tracing::info!("Control peer disconnected; paused media delivery and released input for resume");
				}
			},
			Ok(Some(Event::Receive {
				peer_id, ref packet, ..
			})) => {
				{
					let keys = context.keys_rx.borrow();
					cipher.sync(&keys);
				}
				let authenticated = peers.authenticate_with(peer_id, packet.data(), &mut cipher);
				let decrypted = match authenticated {
					Ok(decrypted) => decrypted,
					// The authenticated client keeps its session; a bad packet is dropped.
					Err(rejection) if peers.active() == Some(peer_id) => {
						tracing::debug!(?rejection, "Dropping control packet from the active peer");
						continue;
					},
					Err(rejection) => {
						tracing::warn!(%peer_id, ?rejection, "Disconnecting unauthenticated control peer");
						peers.disconnect(peer_id);
						host.disconnect_now(peer_id, 0);
						continue;
					},
				};
				let control_message = match ControlMessage::from_decrypted(decrypted) {
					Ok(control_message) => control_message,
					Err(error) => {
						tracing::debug!(?error, "Dropping malformed decrypted control message");
						continue;
					},
				};
				tracing::trace!("Decrypted control message: {control_message:?}");

				match control_message {
					ControlMessage::RequestIdrFrame => {
						video_handle.counters().record_idr_request();
						video_handle.request_idr_frame();
					},
					ControlMessage::InvalidateReferenceFrames { first, last } => {
						video_handle.counters().record_reference_invalidation();
						video_handle.invalidate_reference_frames(first, last);
					},
					ControlMessage::StartB => {
						video_handle.trigger();
						if !audio_triggered {
							audio_trigger.trigger();
							audio_triggered = true;
						}
						send_hdr_mode = true;
					},
					ControlMessage::Ping => {
						peers.keep_alive(peer_id, std::time::Instant::now());
						if let Some(peer) = host.peer(peer_id) {
							video_handle.counters().record_rtt(peer.round_trip_time());
						}
					},
					ControlMessage::InputData(event) => {
						let _ = input_handler.handle_raw_input(event, &feedback_tx).await;
					},
					ControlMessage::HdrMode => {
						tracing::info!("Received HdrMode toggle from client");
					},
					ControlMessage::FrameFecStatus(status) => {
						video_handle.report_fec_status(status);
					},
					ControlMessage::Unknown(message_type) => {
						tracing::trace!("Ignoring unsupported control message type {message_type:#06x}");
					},
					skipped_message => {
						tracing::trace!("Skipped control message: {skipped_message:?}");
					},
				};
			},
			Ok(None) => {
				// Checked only once ENet has no pending event, so a ping that
				// already arrived is credited before its sender can be expired.
				// A detached session has no deadline, so this never repeats
				// against an absent peer.
				if let Some(peer_id) = peers.take_expired(std::time::Instant::now()) {
					tracing::info!(
						%peer_id,
						timeout_secs = stream_timeout.as_secs(),
						"Control peer sent no ping within the stream timeout; detaching it and retaining the session for resume"
					);
					// Graceful, so a client that was merely suspended learns the
					// stream detached; its eventual disconnect event is no longer
					// attributed to anyone.
					if let Some(peer) = host.peer_mut(peer_id) {
						peer.disconnect(0);
					}
					if detach_active_peer(
						&mut input_handler,
						&audio_trigger,
						&video_handle,
						&mut feedback_tx,
						&mut feedback_rx,
					)
					.await
					.is_err()
					{
						break;
					}
				}
			},
			Err(_) => break,
		}

		// Send HDR mode notification after the host.service() match to avoid double mutable borrow.
		let mut sent_hdr = false;
		if send_hdr_mode {
			send_hdr_mode = false;
			if let Some(peer_id) = peers.active() {
				let state = hdr_metadata_rx.borrow_and_update().clone();
				let keys = context.keys_rx.borrow().clone();
				tracing::info!("Informing client: HDR session");
				send_hdr_state(&mut host, peer_id, &state, &keys, &mut cipher, "initial");
				sent_hdr = true;
			}
		}

		// Check for HDR metadata updates from the video pipeline.
		if hdr_metadata_rx.has_changed().unwrap_or(false)
			&& let Some(peer_id) = peers.active()
		{
			let state = hdr_metadata_rx.borrow_and_update().clone();
			let keys = context.keys_rx.borrow().clone();
			send_hdr_state(&mut host, peer_id, &state, &keys, &mut cipher, "metadata update");
			sent_hdr = true;
		}
		if sent_hdr {
			let _ = host.flush().await;
		}
	}

	tracing::debug!("Control stream stopped.");
	context.presence.send_modify(|presence| presence.attached = false);
	if let Some(browser) = browser {
		browser
			.endpoint
			.send_event(BrowserEvent::Ended("The session ended.".to_string()));
	}

	// Notify the client of graceful termination before closing the connection.
	// NVST_DISCONN_SERVER_TERMINATED_CLOSED (0x80030023) is recognized by the
	// client as a graceful shutdown so it does not display an error.
	let termination_payload = build_termination_payload(0x80030023);
	if let Some(peer_id) = peers.active() {
		let keys = context.keys_rx.borrow().clone();
		send_to_peer(
			&mut host,
			peer_id,
			&keys,
			&mut cipher,
			&termination_payload,
			"termination",
		);
	}
	let _ = host.flush().await;

	// Explicitly drop the ENet host before the delay shutdown token
	// to ensure the socket is released before wait_shutdown_complete
	// returns. Without this, the next session's control stream may
	// fail to bind to the same port.
	drop(host);
}
