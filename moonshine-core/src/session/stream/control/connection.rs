//! The ENet control loop: adopts, serves and detaches the authorized peer.

use super::peers::ControlPeers;
use super::roaming::{Action, Roaming};
use super::{feedback::FeedbackCommand, input::InputHandler};
use crate::session::AuthorizationReceiver;
use crate::session::SessionKeysReceiver;
use crate::session::authorization::ClientMover;
use crate::session::browser::BrowserCommand;
use crate::session::browser::BrowserEndpoint;
use crate::session::browser::BrowserEvent;
use crate::session::capture::cursor::{CursorEndpoint, SeparationId};
use crate::session::capture::frame::{Hdr10Metadata, HdrModeState};
use crate::session::capture::phase_lock::{PhaseLockMessage, PhaseLockUpdate};
use crate::session::display_luminance::DisplayLuminance;
use crate::session::error::StreamError;
use crate::session::ids::AuthorizationGeneration;
use crate::session::keys::ActiveKeys;
use crate::session::live_mode::{DynamicParameter, FoundationMode, ModeChange, ModeRequests, ResolutionNotice};
use crate::session::manager::SessionShutdownReason;
use crate::session::pause::{GamePause, Paused};
use crate::session::status::ClientPresence;
use crate::session::stream::audio::AudioStartHandle;
use crate::session::stream::control::input::InputStopped;
use crate::session::stream::encryption::EncryptionPolicy;
use crate::session::stream::port_socket::ControlSocket;
use crate::session::stream::video::VideoStreamHandle;
use async_shutdown::ShutdownManager;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_enet::{Event, Host, Packet, PacketMode, PeerId, PeerState, Timeouts};

use super::ControlStreamContext;
use super::browser::{BrowserControl, browser_commands};
use super::cipher::ControlCipher;
use super::clipboard::{ClipboardEvent, ClipboardSync};
use super::cursor::{ClientPointer, CursorRequest, Delivery};
use super::launch_curtain::LaunchCurtain;
use super::network::NetworkAdaptation;
use super::overlay::{ClientReports, ClockProbe, Message};
use super::pause::{Operation, PauseRequest, state_message};
use super::pc_commands::PcCommands;
use super::presence::publish_presence;
use super::protocol::{ControlMessage, build_hdr_mode_payload, build_termination_payload};
use super::qt_cursor;

/// Encrypt and send a host-originated message. Its envelope sequence number
/// is the GCM nonce counter, so it is allocated from the key's control nonce
/// sequence: it never restarts for a key that was used before (resume with the
/// same key, a new control task, or a later session reusing the key).
fn send_to_peer(
	host: &mut Host,
	peer_id: PeerId,
	keys: &ActiveKeys,
	cipher: &mut ControlCipher,
	payload: &[u8],
	mode: PacketMode,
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
			.send(0, Packet::new(packet, mode))
			.map_err(|e| tracing::warn!("Failed to send {label} to peer: {e}"));
	}
}

enum SeparatePointer {
	Nightjar(ClientPointer),
	Qt(qt_cursor::Pointer),
}

/// The control stream of one session.
///
/// The caller's `WorkerGuard` stops the session when [`Self::run`] returns and
/// holds completion until the ENet host has been dropped. The loop therefore
/// ends only on session shutdown or a genuine control failure: losing the
/// client (disconnect or liveness timeout) detaches the session instead.
struct ControlLoop {
	host: Host,
	/// The host's socket.
	socket: ControlSocket,
	/// Only the peer that authenticated the current generation is dispatched to
	/// and receives feedback.
	peers: ControlPeers,
	/// The browser that owns the current generation, instead of a peer.
	browser: Option<BrowserControl>,
	authorization_rx: AuthorizationReceiver,
	mover: ClientMover,
	encryption_policy: EncryptionPolicy,
	roaming: Roaming,
	keys_rx: SessionKeysReceiver,
	cipher: ControlCipher,
	hdr_metadata_rx: watch::Receiver<HdrModeState>,
	/// The client's HDR display, as told to the compositor.
	display: Option<DisplayLuminance>,
	input: InputHandler,
	video: VideoStreamHandle,
	audio: AudioStartHandle,
	/// The capture clock's display phase lock; `None` when the backend does
	/// not own its clock.
	phase_lock: Option<calloop::channel::Sender<PhaseLockUpdate>>,
	/// The backend's pointer; `None` when its frames always show it.
	cursor: Option<CursorEndpoint>,
	/// The pointer as the client draws it, while it does.
	client_pointer: Option<(SeparationId, SeparatePointer)>,
	/// Pauses the application; `None` when the session launched none.
	pause: Option<PauseControl>,
	/// How far the application's start is, for a client that asked.
	launch_curtain: LaunchCurtain,
	commands: PcCommands,
	clipboard: Option<ClipboardSync>,
	network: NetworkAdaptation,
	mode_requests: ModeRequests,
	game_mode: bool,
	foundation: Option<FoundationControl>,
	/// Numbers every pointer position of the stream.
	pointer_sequence: u32,
	audio_triggered: bool,
	/// Feedback for the client. Replaced with each client, so none reaches the
	/// next one.
	feedback_tx: mpsc::Sender<FeedbackCommand>,
	feedback_rx: mpsc::Receiver<FeedbackCommand>,
	/// The client's statistics overlay. Replaced with each client, too.
	reports: ClientReports,
	presence_tx: Arc<watch::Sender<ClientPresence>>,
	presence: ClientPresence,
	stream_timeout: Duration,
	stop: ShutdownManager<SessionShutdownReason>,
}

/// NVST_DISCONN_SERVER_TERMINATED_CLOSED: clients take it for a graceful end, and
/// show no error.
const TERMINATED_BY_HOST: u32 = 0x8003_0023;

/// How long ENet waits for a client that no longer answers: long enough for a PC or a device
/// that is without a network for a moment, or changes it. `[stream].timeout` may end the wait
/// before.
const PEER_TIMEOUTS: Timeouts = Timeouts {
	limit: 32,
	minimum: Duration::from_secs(30),
	maximum: Duration::from_secs(30),
};

/// Why the control loop ends although the session did not stop.
#[derive(Debug, thiserror::Error)]
enum ControlEnded {
	#[error("the ENet host failed: {0}")]
	Enet(#[from] tokio_enet::Error),
	#[error(transparent)]
	Input(#[from] InputStopped),
	#[error("cannot detach the client: {0}")]
	Media(#[from] StreamError),
}

/// What ended a wait for control traffic.
enum Wake {
	/// ENet's next event, or none for a while.
	Enet(Option<Event>),
	/// Feedback, HDR state or an authorization was served already.
	Served,
	Stop,
}

/// A notification channel lives exactly as long as the peer that sent StartB.
struct FoundationControl {
	tx: mpsc::Sender<ResolutionNotice>,
	rx: mpsc::Receiver<ResolutionNotice>,
}

async fn resolution_notice(control: &mut Option<FoundationControl>) -> ResolutionNotice {
	if let Some(control) = control
		&& let Some(notice) = control.rx.recv().await
	{
		return notice;
	}
	std::future::pending().await
}

/// What the control stream starts and steers for its client.
pub(super) struct ClientMedia {
	pub video: VideoStreamHandle,
	pub audio: AudioStartHandle,
	pub hdr_metadata: watch::Receiver<HdrModeState>,
	pub phase_lock: Option<calloop::channel::Sender<PhaseLockUpdate>>,
	pub cursor: Option<CursorEndpoint>,
	pub pause_after_disconnect: Option<Duration>,
	pub commands: PcCommands,
	pub clipboard: Option<ClipboardSync>,
}

pub(super) async fn run_control_loop(
	stream_timeout: Duration,
	(host, socket): (Host, ControlSocket),
	mut input: InputHandler,
	media: ClientMedia,
	context: ControlStreamContext,
	stop: ShutdownManager<SessionShutdownReason>,
) {
	let ControlStreamContext {
		game_mode,
		keys_rx,
		mut authorization_rx,
		mover,
		encryption_policy,
		presence: presence_tx,
		launch,
		mode_requests,
		pause,
	} = context;
	let (generation, endpoint) = current_owner(&mut authorization_rx);
	input.set_moonlight_tvos_workaround(crate::clients::settings::moonlight_tvos_workaround(
		&authorization_rx.borrow().options().settings,
	));
	let mut launch_curtain = LaunchCurtain::new(launch);
	launch_curtain.begin(authorization_rx.borrow().options().launch_curtain, Instant::now());
	// Read again on the first pass, which applies the permissions.
	authorization_rx.mark_changed();
	let presence = ClientPresence {
		generation,
		..Default::default()
	};
	presence_tx.send_replace(presence);
	let (feedback_tx, feedback_rx) = feedback_channel();
	let cipher = ControlCipher::from_keys(&keys_rx.borrow());
	let network = NetworkAdaptation::new(media.video.adaptation().clone(), media.video.rate_control.clone());
	let display = authorization_rx.borrow().options().display_luminance;
	let mut control = ControlLoop {
		host,
		socket,
		peers: ControlPeers::new(generation, stream_timeout),
		browser: endpoint.and_then(BrowserControl::adopt),
		authorization_rx,
		mover,
		encryption_policy,
		roaming: Roaming::default(),
		keys_rx,
		cipher,
		hdr_metadata_rx: media.hdr_metadata,
		display: None,
		input,
		video: media.video,
		audio: media.audio,
		phase_lock: media.phase_lock,
		cursor: media.cursor,
		client_pointer: None,
		pause: pause.map(|game| PauseControl::new(game, media.pause_after_disconnect)),
		pointer_sequence: 0,
		launch_curtain,
		commands: media.commands,
		clipboard: media.clipboard,
		network,
		mode_requests,
		game_mode,
		foundation: None,
		audio_triggered: false,
		feedback_tx,
		feedback_rx,
		reports: ClientReports::default(),
		presence_tx,
		presence,
		stream_timeout,
		stop,
	};
	// A resume may have come between the launch and this first stream.
	control.show_on(display);
	control.run().await;
}

fn feedback_channel() -> (mpsc::Sender<FeedbackCommand>, mpsc::Receiver<FeedbackCommand>) {
	mpsc::channel(10)
}

/// The current generation and, if a browser owns it, its endpoint.
fn current_owner(
	authorization_rx: &mut AuthorizationReceiver,
) -> (AuthorizationGeneration, Option<Arc<BrowserEndpoint>>) {
	let authorization = authorization_rx.borrow_and_update();
	(authorization.generation(), authorization.browser().cloned())
}

/// The application's pause as this loop follows it.
struct PauseControl {
	game: Arc<GamePause>,
	state: watch::Receiver<Option<Paused>>,
	/// Answers to the client's requests. Replaced with each client.
	answers: (mpsc::Sender<Message>, mpsc::Receiver<Message>),
	/// What the client was last told, once it asked.
	reported: Option<Paused>,
	asked: bool,
	/// How long an application without a stream keeps running, if limited.
	patience: Option<Duration>,
	/// When it is paused; `None` while a client streams it.
	due: Option<Instant>,
}

impl PauseControl {
	fn new(game: Arc<GamePause>, patience: Option<Duration>) -> Self {
		Self {
			state: game.subscribe(),
			game,
			answers: mpsc::channel(4),
			reported: None,
			asked: false,
			patience,
			due: None,
		}
	}

	/// Pause the application, whose client did not come back.
	fn pause_abandoned(&mut self) {
		self.due = None;
		let game = self.game.clone();
		tokio::spawn(async move {
			match game.pause().await {
				Ok(_) => tracing::info!("No client came back; the application stays paused until the next stream"),
				Err(error) => tracing::warn!(%error, "Cannot pause the application after its client left"),
			}
		});
	}
}

/// The application was paused or resumed, or an attempt to do so ended (with
/// its answer). Pauses the application when its client stayed away.
async fn pause_changed(pause: &mut Option<PauseControl>) -> Option<Message> {
	let Some(pause) = pause else {
		return std::future::pending().await;
	};
	let due = pause.due;
	let abandoned = async {
		match due {
			Some(due) => tokio::time::sleep_until(due.into()).await,
			None => std::future::pending().await,
		}
	};
	tokio::select! {
		// The sender lives in `pause.game`.
		_ = pause.state.changed() => None,
		answer = pause.answers.1.recv() => answer,
		() = abandoned => {
			pause.pause_abandoned();
			None
		},
	}
}

/// An application copied something for a client that wants it.
async fn clipboard_changed(clipboard: &mut Option<ClipboardSync>) -> ClipboardEvent {
	match clipboard {
		Some(clipboard) if clipboard.wanted() => clipboard.event().await,
		_ => std::future::pending().await,
	}
}

/// The backend reported a new pointer. Never ends without one that reports.
async fn pointer_changed(cursor: &mut Option<CursorEndpoint>) {
	if let Some(cursor) = cursor
		&& cursor.view.changed().await.is_ok()
	{
		return;
	}
	std::future::pending().await
}

impl ControlLoop {
	async fn run(mut self) {
		while !self.stop.is_shutdown_triggered() {
			if let Err(error) = self.pass().await {
				// Workers end in any order once the session stops.
				if !self.stop.is_shutdown_triggered() {
					tracing::error!(%error, "The control stream cannot go on");
					// Before the input handler is dropped: its thread then ends
					// too, and could be recorded as the reason instead.
					let _ = self.stop.trigger_shutdown(SessionShutdownReason::ControlStreamStopped);
				}
				break;
			}
		}
		tracing::debug!("Control stream stopped.");
		self.close().await;
	}

	/// Serve what is pending, then at most one ENet event.
	async fn pass(&mut self) -> Result<(), ControlEnded> {
		self.adopt_current_generation().await?;
		self.input.flush_touchpad(&self.feedback_tx).await?;
		// Reports the previous pass's outcome.
		let curtain = self.launch_curtain.shown();
		publish_presence(
			&self.presence_tx,
			&self.peers,
			&self.browser,
			curtain,
			&mut self.presence,
		);
		self.send_queued_feedback().await;
		self.send_due_reports().await;
		self.send_due_pointer().await;

		let event = match self.wait_for_traffic().await? {
			Wake::Enet(event) => event,
			Wake::Served => return Ok(()),
			Wake::Stop => return Ok(()),
		};
		// A launch/resume may have completed while servicing; never attribute an
		// event from a replaced generation's peer to the new one.
		self.adopt_current_generation().await?;
		self.input.flush_touchpad(&self.feedback_tx).await?;
		let started = match event {
			Some(event) => self.handle_event(event).await?,
			None => {
				self.expire_silent_peer().await?;
				false
			},
		};

		// The state a new client needs first, else a change of the content's.
		if started {
			self.send_hdr_state("initial").await;
		} else if self.hdr_metadata_rx.has_changed().unwrap_or(false) {
			self.send_hdr_state("metadata update").await;
		}
		Ok(())
	}

	/// Wait for an ENet event, a browser's command, feedback, an HDR change or a new
	/// authorization.
	///
	/// `Host::recv` may lose the `select!` at any time without losing an event or a packet.
	/// While it is waited for, ENet sends its pings and lost packets when they are due.
	async fn wait_for_traffic(&mut self) -> Result<Wake, ControlEnded> {
		// A browser that never stops must not keep ENet waiting.
		if self.browser.as_mut().is_some_and(BrowserControl::take_burst)
			&& let Ok(event) = tokio::time::timeout(Duration::from_millis(1), self.host.recv()).await
		{
			return Ok(Wake::Enet(Some(event?)));
		}
		let attached = self.peers.active().is_some();
		// What the `select!` below does not wait for, such as a client that fell silent, is
		// looked at this often.
		let timeout = Duration::from_millis(if attached { 100 } else { 250 });
		let timeout = self.input.touchpad_deadline().map_or(timeout, |deadline| {
			timeout.min(deadline.saturating_duration_since(Instant::now()))
		});
		let curtain = self.launch_curtain.due_at().filter(|_| attached);
		let pointer = match &self.client_pointer {
			Some((_, SeparatePointer::Qt(pointer))) => pointer.due_at(),
			_ => None,
		};
		let timeout = self
			.reports
			.due_at()
			.into_iter()
			.chain(curtain)
			.chain(pointer)
			.min()
			.map_or(timeout, |due| {
				timeout.min(due.saturating_duration_since(Instant::now()))
			});
		tokio::select! {
			biased;
			_ = self.stop.wait_shutdown_triggered() => Ok(Wake::Stop),
			Ok(()) = self.authorization_rx.changed() => {
				// The channel is marked seen here; the next pass compares generations.
				self.adopt_generation().await?;
				Ok(Wake::Served)
			},
			(commands, left) = browser_commands(&mut self.browser) => {
				self.serve_browser(commands, left).await?;
				Ok(Wake::Served)
			},
			Some(command) = self.feedback_rx.recv() => {
				if self.send_feedback(command) {
					while let Ok(more) = self.feedback_rx.try_recv() {
						self.send_feedback(more);
					}
					self.host.flush().await;
				}
				Ok(Wake::Served)
			},
			notice = resolution_notice(&mut self.foundation) => {
				let current = {
					let grant = self.authorization_rx.borrow();
					grant.generation() == self.peers.generation() && !grant.dismissed()
				};
				if current {
					self.send_to_client(&notice.packet(), "resolution change");
					self.host.flush().await;
				}
				if let Some(sent) = notice.sent {
					let _ = sent.send(());
				}
				Ok(Wake::Served)
			},
			Ok(()) = self.hdr_metadata_rx.changed(), if attached => {
				self.send_hdr_state("metadata update").await;
				Ok(Wake::Served)
			},
			() = pointer_changed(&mut self.cursor), if self.client_pointer.is_some() => {
				self.send_pointer().await;
				Ok(Wake::Served)
			},
			() = self.launch_curtain.changed(), if attached => Ok(Wake::Served),
			event = clipboard_changed(&mut self.clipboard), if attached => {
				self.share_copy(event).await;
				Ok(Wake::Served)
			},
			answer = pause_changed(&mut self.pause) => {
				self.follow_pause(answer).await?;
				Ok(Wake::Served)
			},
			event = self.host.recv() => Ok(Wake::Enet(Some(event?))),
			// Last, so that what already arrived comes first.
			() = tokio::time::sleep(timeout) => Ok(Wake::Enet(None)),
		}
	}

	async fn adopt_current_generation(&mut self) -> Result<(), ControlEnded> {
		if self.authorization_rx.has_changed().unwrap_or(false) {
			self.adopt_generation().await?;
		}
		Ok(())
	}

	/// Follow a replaced launch/resume generation: disconnect its peers.
	///
	/// The previous client is disconnected gracefully so a still-running Moonlight
	/// instance learns that another resume took over. Unauthorized peers are
	/// instead reset immediately, which frees their slot without waiting for an
	/// acknowledgement they control.
	async fn adopt_generation(&mut self) -> Result<(), ControlEnded> {
		let (generation, endpoint) = current_owner(&mut self.authorization_rx);
		let permissions = self.authorization_rx.borrow().permissions();
		if generation == self.peers.generation() {
			// The operator may have changed what the client may send.
			self.input.set_permissions(permissions).await?;
			if self.authorization_rx.borrow().dismissed() {
				self.dismiss_client().await?;
			} else if matches!(self.client_pointer, Some((_, SeparatePointer::Qt(_))))
				&& self.authorization_rx.borrow().qt_cursor_hdr() == Some(true)
			{
				self.keep_qt_cursor_in_video().await;
			}
			return Ok(());
		}
		let had_owner = self.peers.active().is_some() || self.browser.is_some();
		if let Some(previous) = self.browser.take() {
			tracing::info!("Another client took over the session from the browser");
			previous
				.endpoint
				.send_event(BrowserEvent::Ended("Another device took over the stream.".to_string()));
		}
		// A browser's generation is owned by the browser from the start: the web interface
		// authenticated it, and there is no network peer to wait for.
		self.browser = endpoint.and_then(BrowserControl::adopt);
		let stale_peers = self.peers.begin_generation(generation);
		self.forget_client().await?;
		let asked = self.authorization_rx.borrow().options().launch_curtain;
		self.launch_curtain.begin(asked, Instant::now());
		let display = self.authorization_rx.borrow().options().display_luminance;
		self.show_on(display);
		if had_owner {
			self.input.reset().await?;
		}
		self.input
			.set_moonlight_tvos_workaround(crate::clients::settings::moonlight_tvos_workaround(
				&self.authorization_rx.borrow().options().settings,
			));
		let choice = self.authorization_rx.borrow().options().gamepad;
		self.input.choose_gamepad(choice).await?;
		self.input.set_permissions(permissions).await?;
		for peer_id in stale_peers {
			tracing::info!(%peer_id, "Disconnecting control peer of a replaced launch/resume generation");
			self.host.disconnect(peer_id, 0);
		}
		self.host.flush().await;
		Ok(())
	}

	/// End the client's stream as if it had disconnected.
	async fn dismiss_client(&mut self) -> Result<(), ControlEnded> {
		if self.peers.active().is_none() {
			return Ok(());
		}
		// Else the client takes it for a lost connection and comes back.
		self.send_to_client(&build_termination_payload(TERMINATED_BY_HOST), "termination");
		self.host.flush().await;
		let Some(peer_id) = self.peers.dismiss() else {
			return Ok(());
		};
		tracing::info!(%peer_id, "The client ended its stream from outside of it; the session goes on");
		self.host.disconnect(peer_id, 0);
		self.host.flush().await;
		self.detach_client().await
	}

	/// Drop everything the client asked for or is still to be sent.
	async fn forget_client(&mut self) -> Result<(), ControlEnded> {
		if self.foundation.take().is_some() {
			self.mode_requests.send_if_modified(|pending| {
				if matches!(pending, Some((_, ModeChange::Foundation(_)))) {
					*pending = None;
					true
				} else {
					false
				}
			});
		}
		(self.feedback_tx, self.feedback_rx) = feedback_channel();
		self.reports = ClientReports::default();
		self.launch_curtain.begin(false, Instant::now());
		self.input.follow_keyboard(None);
		self.stop_client_pointer();
		if let Some(clipboard) = &mut self.clipboard {
			clipboard.forget_client();
		}
		self.network.forget_client();
		if let Some(pause) = &mut self.pause {
			pause.asked = false;
			pause.answers = mpsc::channel(4);
			// Until a stream starts: a client that only connects may still fail.
			pause.due = pause.patience.map(|patience| Instant::now() + patience);
			// Its attempt to pause may still fail, with nobody left to hear it.
			let paused = pause.game.state().is_some();
			self.input.set_paused(paused).await?;
		}
		Ok(())
	}

	/// Get what an application copied, or send it to the client.
	async fn share_copy(&mut self, event: ClipboardEvent) {
		// The operator may have taken the permission away.
		let allowed = self.authorization_rx.borrow().permissions().clipboard;
		let Some(clipboard) = self.clipboard.as_mut().filter(|_| allowed) else {
			return;
		};
		match event {
			ClipboardEvent::Copied(copied) => clipboard.fetch(copied),
			ClipboardEvent::Read(item) => {
				if let Some(message) = clipboard.message(&item) {
					self.send_to_client(&message.as_packet(), "clipboard");
					self.host.flush().await;
				}
			},
		}
	}

	/// Detach the session from its retired client: release the input it
	/// holds, drop feedback queued for it and stop high-bitrate traffic to its UDP
	/// endpoints. The application, compositor and stream workers are retained;
	/// `/resume` + ANNOUNCE/PLAY activate the next media epochs for a new peer.
	///
	/// Shared by a clean ENet disconnect, a liveness timeout and a browser that
	/// left, so that client loss always leaves the same resumable state. Call it
	/// only after `ControlPeers` has retired the peer, so a stale peer's event can
	/// never detach its replacement. An error means a session subsystem is gone
	/// and is fatal.
	async fn detach_client(&mut self) -> Result<(), ControlEnded> {
		self.forget_client().await?;
		// The next client starts from the host's own timing.
		self.send_phase_lock(PhaseLockUpdate::Release);
		self.input.reset().await?;
		self.audio.pause_for_reconfigure().await?;
		self.video.pause_for_reconfigure().await?;
		Ok(())
	}

	/// Forward a display phase lock update to the capture clock. A compositor
	/// that already stopped takes no more; the session is ending anyway.
	fn send_phase_lock(&self, update: PhaseLockUpdate) {
		if let Some(phase_lock) = &self.phase_lock {
			let _ = phase_lock.send(update);
		}
	}

	/// The client starts or stops drawing the pointer. Every start is a new
	/// session: the client has forgotten what it was sent before.
	async fn follow_cursor_request(&mut self, request: CursorRequest) {
		{
			let grant = self.authorization_rx.borrow();
			if grant.generation() != self.peers.generation()
				|| crate::clients::settings::cursor_in_video(&grant.options().settings)
			{
				return;
			}
		}
		let Some(cursor) = self
			.cursor
			.as_mut()
			.filter(|_| !matches!(self.client_pointer, Some((_, SeparatePointer::Qt(_)))))
		else {
			return;
		};
		match request {
			CursorRequest::Draw { max_edge, place } => {
				let previous = self.client_pointer.as_ref().map(|(id, _)| *id);
				let id = previous.unwrap_or_else(SeparationId::new);
				if cursor.separate.send(Some(id)).is_ok() {
					self.client_pointer = Some((id, SeparatePointer::Nightjar(ClientPointer::new(max_edge, place))));
					if previous.is_some() {
						self.send_pointer().await;
					}
				}
			},
			CursorRequest::Stop => self.stop_client_pointer(),
		}
	}

	/// Qt requests the mode over the encrypted control connection. Keep an
	/// HDR-capable epoch composited even while its scene is SDR, so the
	/// pointer uses the same reference white as the rest of the picture.
	async fn follow_qt_cursor_mode(&mut self, mode: qt_cursor::Mode) {
		let hdr = {
			let grant = self.authorization_rx.borrow();
			if !self.game_mode
				|| self.cursor.is_none()
				|| matches!(self.client_pointer, Some((_, SeparatePointer::Nightjar(_))))
				|| grant.generation() != self.peers.generation()
			{
				return;
			}
			let Some(hdr) = grant.qt_cursor_hdr() else { return };
			hdr
		};
		match mode {
			qt_cursor::Mode::Video => self.stop_client_pointer(),
			qt_cursor::Mode::Local if hdr => self.keep_qt_cursor_in_video().await,
			qt_cursor::Mode::Local if self.client_pointer.is_none() => {
				let cursor = self.cursor.as_mut().expect("Game Mode cursor");
				let id = SeparationId::new();
				if cursor.separate.send(Some(id)).is_ok() {
					self.client_pointer = Some((id, SeparatePointer::Qt(qt_cursor::Pointer::default())));
				}
			},
			qt_cursor::Mode::Local => {},
		}
	}

	async fn keep_qt_cursor_in_video(&mut self) {
		self.send_to_client(&qt_cursor::hidden().as_packet(), "Qt cursor hidden for HDR");
		self.host.flush().await;
		self.stop_client_pointer();
	}

	/// Carry out a pause or resume off this loop, which keeps the connection
	/// alive meanwhile. `follow_pause` sends the answer.
	async fn follow_pause_request(&mut self, request: PauseRequest) {
		let Some(pause) = &self.pause else {
			return;
		};
		// Before the application stops reading; `follow_pause` undoes it if the
		// pause fails.
		if request.operation == Operation::Pause && self.input.set_paused(true).await.is_err() {
			return;
		}
		let (game, answers) = (pause.game.clone(), pause.answers.0.clone());
		tokio::spawn(async move {
			let _ = answers.send(request.carry_out(&game).await).await;
		});
	}

	/// The application was paused or resumed, or an attempt ended with `answer`
	/// for the client.
	async fn follow_pause(&mut self, answer: Option<Message>) -> Result<(), ControlEnded> {
		let Some(pause) = &mut self.pause else {
			return Ok(());
		};
		let paused = *pause.state.borrow_and_update();
		self.input.set_paused(paused.is_some()).await?;
		let changed = std::mem::replace(&mut pause.reported, paused) != paused;
		// A client that never asked does not know the message.
		let message = answer.or_else(|| (changed && pause.asked).then(|| state_message(0, paused)));
		if let Some(message) = message {
			self.send_to_client(&message.as_packet(), "pause state");
			self.host.flush().await;
		}
		Ok(())
	}

	/// Frames show the pointer again.
	fn stop_client_pointer(&mut self) {
		if self.client_pointer.take().is_some()
			&& let Some(cursor) = &self.cursor
		{
			let _ = cursor.separate.send(None);
		}
	}

	async fn send_pointer(&mut self) {
		let Some(cursor) = &mut self.cursor else {
			return;
		};
		let Some(view) = cursor.view.borrow_and_update().clone() else {
			return;
		};
		let Some((id, pointer)) = &mut self.client_pointer else {
			return;
		};
		// Only the compositor's report for this separation can reach the
		// peer. It may have published another old report before switching over.
		if view.separation != *id {
			return;
		}
		let sent = match pointer {
			SeparatePointer::Qt(pointer) => {
				let messages = pointer.update(&view, Instant::now());
				for message in &messages {
					self.send_to_client(&message.as_packet(), "Qt cursor");
				}
				!messages.is_empty()
			},
			SeparatePointer::Nightjar(pointer) => {
				let messages = pointer.update(&view, &mut self.pointer_sequence);
				for (message, delivery) in &messages {
					let mode = match delivery {
						Delivery::Reliable => PacketMode::ReliableSequenced,
						Delivery::Unreliable => PacketMode::Unsequenced,
					};
					self.send_to_client_as(&message.as_packet(), mode, "pointer");
				}
				!messages.is_empty()
			},
		};
		if sent {
			self.host.flush().await;
		}
	}

	/// Send the pointer image that waited for its turn, if that came.
	async fn send_due_pointer(&mut self) {
		if let Some((_, SeparatePointer::Qt(pointer))) = &mut self.client_pointer
			&& pointer.take_due(Instant::now())
		{
			self.send_pointer().await;
		}
	}

	/// Forward all queued feedback (bounded by the channel), so producers that
	/// coalesce on a full channel catch up within one pass.
	async fn send_queued_feedback(&mut self) {
		let mut sent = false;
		while let Ok(command) = self.feedback_rx.try_recv() {
			sent |= self.send_feedback(command);
		}
		if sent {
			self.host.flush().await;
		}
	}

	/// Send feedback to the browser or queue it for the active peer; false when nothing is queued.
	fn send_feedback(&mut self, command: FeedbackCommand) -> bool {
		if let Some(browser) = &self.browser {
			browser.endpoint.send_event(BrowserEvent::Feedback(command.as_packet()));
			return false;
		}
		if self.peers.active().is_none() {
			return false;
		}
		tracing::debug!("Sending control feedback command: {command:?}");
		self.send_to_client(&command.as_packet(), "feedback");
		true
	}

	fn send_to_client(&mut self, payload: &[u8], label: &str) {
		self.send_to_client_as(payload, PacketMode::ReliableSequenced, label);
	}

	fn send_to_client_as(&mut self, payload: &[u8], mode: PacketMode, label: &str) {
		if let Some(peer_id) = self.peers.active() {
			let keys = self.keys_rx.borrow().clone();
			send_to_peer(&mut self.host, peer_id, &keys, &mut self.cipher, payload, mode, label);
		}
	}

	/// Send messages for the client's overlay at once. They may be lost, and
	/// never hold up or wait behind anything else on the channel.
	async fn send_overlay(&mut self, messages: impl IntoIterator<Item = Message>) {
		let mut sent = false;
		for message in messages {
			self.send_to_client_as(&message.as_packet(), PacketMode::Unsequenced, "overlay statistics");
			sent = true;
		}
		if sent {
			self.host.flush().await;
		}
	}

	async fn send_due_reports(&mut self) {
		let now = Instant::now();
		if self.reports.due_at().is_some_and(|due| due <= now) {
			let messages = self.reports.due(self.video.telemetry(), now);
			self.send_overlay(messages).await;
		}
		let generation = self.peers.generation();
		if self.peers.active().is_some()
			&& let Some(message) = self.network.notice(generation, now)
		{
			self.send_to_client(&message.as_packet(), "link notice");
			self.host.flush().await;
		}
		// The first message waits for the client: it is the newest state then.
		let lifted = self.authorization_rx.borrow().curtain_lifted();
		if self.peers.active().is_some()
			&& let Some(message) = self.launch_curtain.poll(now, lifted)
		{
			self.send_to_client(&message.as_packet(), "launch curtain");
			self.host.flush().await;
		}
	}

	async fn answer_clock_probe(&mut self, probe: ClockProbe, received: std::time::Instant) {
		let answer = probe.answer(self.video.telemetry(), received);
		self.send_overlay(answer).await;
	}

	/// The client shows the stream on `display` now. Applications keep it once the
	/// client is gone. Desktop Mode has no use for it: the desktop has displays of
	/// its own.
	fn show_on(&mut self, display: Option<DisplayLuminance>) {
		self.display = display.filter(|_| self.cursor.is_some());
		self.input.follow_display(self.display);
	}

	/// Tell the active peer the current HDR state, with the same values as the
	/// bitstream metadata of the frame (see `Hdr10Metadata::for_stream`). Without
	/// a peer the state stays unseen, for the next one.
	///
	/// Before a client's first frame the state is still the previous client's or
	/// empty. What the frame will say of an undeclared picture is known already, and
	/// saying it at once spares the client's decoder a change of metadata.
	async fn send_hdr_state(&mut self, label: &str) {
		if self.peers.active().is_none() {
			return;
		}
		let state = self.hdr_metadata_rx.borrow_and_update().clone();
		let metadata = (state.enabled && !state.hlg).then(|| {
			let declared = state.metadata.filter(|metadata| !metadata.assumed);
			Hdr10Metadata::for_stream(declared.or(self.display.map(DisplayLuminance::hdr_metadata)).as_ref())
		});
		self.send_to_client(&build_hdr_mode_payload(state.enabled, metadata.as_ref()), label);
		tracing::debug!("Sent HDR mode ({label}) to client: enabled={}", state.enabled);
		self.host.flush().await;
	}

	fn start_streams(&mut self) {
		// Whoever starts a stream wants to play. Also ends a pause that the last
		// client asked for and that is still under way.
		if let Some(pause) = &mut self.pause {
			pause.due = None;
			let game = pause.game.clone();
			tokio::spawn(async move {
				if let Err(error) = game.resume().await {
					tracing::error!(%error, "Cannot resume the paused application for a new stream");
				}
			});
		}
		self.video.trigger();
		if !self.audio_triggered {
			self.audio.trigger();
			self.audio_triggered = true;
		}
	}

	/// Serve the browser's queued commands.
	async fn serve_browser(&mut self, commands: Vec<BrowserCommand>, left: bool) -> Result<(), ControlEnded> {
		for command in commands {
			match command {
				BrowserCommand::Start => self.start_streams(),
				BrowserCommand::Input(event) => {
					self.input.handle_raw_input(&event, &self.feedback_tx).await;
				},
				BrowserCommand::RequestKeyFrame => self.video.request_idr_frame(),
				BrowserCommand::InvalidateReferenceFrames { first, last } => {
					self.video.invalidate_reference_frames(first, last);
				},
			}
		}
		if left {
			tracing::info!("The browser left; paused media delivery and released input for resume");
			self.browser = None;
			self.detach_client().await?;
		}
		Ok(())
	}

	/// Handle one ENet event; true when the client started its streams.
	async fn handle_event(&mut self, event: Event) -> Result<bool, ControlEnded> {
		match event {
			Event::Connect { peer_id, data } => {
				let from = self.host.peer_mut(peer_id).map(|peer| {
					peer.set_timeouts(PEER_TIMEOUTS);
					peer.address()
				});
				if !self.peers.connect(peer_id, from, data, &self.authorization_rx.borrow()) {
					tracing::warn!(
						?from,
						"Rejected control connection that is not authorized for the current session"
					);
					self.host.disconnect_now(peer_id, 0);
				}
				Ok(false)
			},
			Event::Disconnect { peer_id, .. } => {
				// Peers of a replaced generation (or an already expired owner) were
				// already forgotten, so an old client disconnecting after resume
				// cannot detach the new epoch.
				if self.peers.disconnect(peer_id) {
					self.detach_client().await?;
					tracing::info!("Control peer disconnected; paused media delivery and released input for resume");
				}
				Ok(false)
			},
			Event::Receive {
				peer_id, ref packet, ..
			} => Ok(self.handle_packet(peer_id, packet.data()).await),
			Event::Intercepted { address, ref data } => {
				self.handle_roaming(address, data).await;
				// Anybody can send such datagrams. A steady stream of them must not
				// keep the quiet moment away in which a silent client expires.
				self.expire_silent_peer().await?;
				Ok(false)
			},
			event => {
				tracing::debug!(?event, "Ignoring an unknown ENet event");
				Ok(false)
			},
		}
	}

	/// Follow the client to another address. Its video, sound and microphone go
	/// on there because they read the address from the authorization.
	async fn handle_roaming(&mut self, source: SocketAddr, datagram: &[u8]) {
		// Nobody to move, or a browser, which has no address here.
		let Some((peer_id, current)) = self
			.peers
			.active()
			.and_then(|peer_id| Some((peer_id, self.host.peer(peer_id)?.address())))
		else {
			return;
		};
		let keys = self.keys_rx.borrow().clone();
		let may_move = |address: SocketAddr| self.mover.may_move(address.ip(), self.encryption_policy);
		let now = Instant::now();
		let answer = match self
			.roaming
			.handle(keys.material(), datagram, source, current, may_move, now)
		{
			Some(Action::Reply(answer)) => answer,
			Some(Action::Move(answer)) => {
				if !self
					.mover
					.move_client(self.peers.generation(), source.ip(), self.encryption_policy)
				{
					return;
				}
				if let Some(peer) = self.host.peer_mut(peer_id) {
					peer.set_address(source);
				}
				self.socket.settle(source);
				tracing::info!(from = %current, to = %source, "The client's address changed; its stream goes on there");
				// Media follow with the client's next pings, and start with this.
				self.video.request_idr_frame();
				answer
			},
			Some(Action::Refused) => {
				tracing::info!(
					address = %source,
					"The client moved to where this stream would need encryption; it has to reconnect"
				);
				return;
			},
			None => return,
		};
		if let Err(error) = self.host.send_to(&answer, source).await {
			tracing::debug!(%error, %source, "Cannot answer a roaming client");
		}
	}

	fn enable_foundation_control(&mut self) {
		let grant = self.authorization_rx.borrow();
		let eligible = self.game_mode
			&& grant.generation() == self.peers.generation()
			&& crate::clients::settings::mac_foundation(&grant.options().settings);
		if eligible && self.foundation.is_none() {
			let (tx, rx) = mpsc::channel(1);
			self.foundation = Some(FoundationControl { tx, rx });
		}
	}

	fn change_foundation_parameter(&mut self, parameter: DynamicParameter) {
		let Some(control) = &self.foundation else {
			return;
		};
		let generation = self.peers.generation();
		let grant = self.authorization_rx.borrow();
		if grant.generation() != generation || grant.dismissed() {
			return;
		}
		if let DynamicParameter::Bitrate(bitrate) = parameter {
			let bitrate = crate::clients::settings::within_limit(&grant.options().settings, bitrate as usize);
			if let Err(error) = self.video.rate_control.request_by_client(generation, bitrate as u32) {
				tracing::debug!(%error, "Cannot stage the client's live bitrate");
			}
			return;
		}
		drop(grant);
		self.send_phase_lock(PhaseLockUpdate::Release);
		self.mode_requests.send_modify(|pending| {
			let mut mode = match pending.take() {
				Some((owner, ModeChange::Foundation(mode))) if owner == generation => mode,
				_ => FoundationMode {
					size: None,
					fps: None,
					notices: control.tx.clone(),
				},
			};
			match parameter {
				DynamicParameter::Resolution(width, height) => mode.size = Some((width, height)),
				DynamicParameter::FrameRate(fps) => mode.fps = Some(fps),
				DynamicParameter::Bitrate(_) => unreachable!("staged above"),
			}
			*pending = Some((generation, ModeChange::Foundation(mode)));
		});
	}

	/// Authenticate and dispatch a packet; true when it started the streams.
	async fn handle_packet(&mut self, peer_id: PeerId, data: &[u8]) -> bool {
		let received = Instant::now();
		self.cipher.sync(&self.keys_rx.borrow());
		let known = self.peers.active();
		let decrypted = match self.peers.authenticate_with(peer_id, data, &mut self.cipher) {
			Ok(decrypted) => {
				if known != Some(peer_id)
					&& let Some(peer) = self.host.peer(peer_id)
				{
					self.socket.settle(peer.address());
				}
				decrypted
			},
			// The authenticated client keeps its session; a bad packet is dropped.
			Err(rejection) if self.peers.active() == Some(peer_id) => {
				tracing::debug!(?rejection, "Dropping control packet from the active peer");
				return false;
			},
			Err(rejection) => {
				tracing::warn!(%peer_id, ?rejection, "Disconnecting unauthenticated control peer");
				self.peers.disconnect(peer_id);
				self.host.disconnect_now(peer_id, 0);
				return false;
			},
		};
		let message = match ControlMessage::from_decrypted(decrypted) {
			Ok(message) => message,
			Err(error) => {
				tracing::debug!(?error, "Dropping malformed decrypted control message");
				return false;
			},
		};
		tracing::trace!("Decrypted control message: {message:?}");
		match message {
			ControlMessage::RequestIdrFrame => {
				self.video.counters().record_idr_request();
				self.video.request_idr_frame();
			},
			ControlMessage::InvalidateReferenceFrames { first, last } => {
				self.video.counters().record_reference_invalidation();
				self.video.invalidate_reference_frames(first, last);
			},
			ControlMessage::FrameDecoded(frame) => {
				tracing::trace!(frame, "The client confirmed a frame");
				self.video.acknowledge_reference_frame(frame);
			},
			ControlMessage::StartB => {
				// A new client epoch starts from the host's own timing, also
				// when it replaced the previous peer without a detach.
				self.send_phase_lock(PhaseLockUpdate::Release);
				self.start_streams();
				self.enable_foundation_control();
				return true;
			},
			ControlMessage::Ping => {
				self.peers.keep_alive(peer_id, Instant::now());
				if let Some(rtt) = self
					.host
					.peer_mut(peer_id)
					.and_then(|peer| peer.take_measured_round_trip())
				{
					self.video.counters().record_rtt(rtt.as_millis() as u32);
				}
			},
			ControlMessage::InputData(event) => {
				self.input.handle_raw_input(event, &self.feedback_tx).await;
			},
			ControlMessage::HdrMode => {
				tracing::info!("Received HdrMode toggle from client");
			},
			ControlMessage::FrameFecStatus(status) => {
				self.video.report_fec_status(status);
			},
			ControlMessage::LossReport(Some(report)) => {
				tracing::trace!(?report, "The client reports its losses");
				self.video.report_loss(report);
			},
			ControlMessage::LossReport(None) => {
				tracing::debug!("Ignoring an unreadable loss report");
			},
			ControlMessage::ModeRequest(Some(request)) => {
				tracing::debug!(?request, "The client asks for another mode");
				// The lock belongs to the old rate; its next reports lock again.
				self.send_phase_lock(PhaseLockUpdate::Release);
				self.mode_requests
					.send_replace(Some((self.peers.generation(), ModeChange::Full(request))));
			},
			ControlMessage::ModeRequest(None) => {
				tracing::debug!("Ignoring an unusable mode request");
			},
			ControlMessage::DynamicParameter(Some(parameter)) => self.change_foundation_parameter(parameter),
			ControlMessage::DynamicParameter(None) => {},
			ControlMessage::ArrivalReport(Some(report)) => {
				let generation = self.peers.generation();
				self.network.follow(&report, generation, received);
			},
			ControlMessage::ArrivalReport(None) => {
				tracing::debug!("Ignoring an unreadable arrival report");
			},
			ControlMessage::LinkNotices(wanted) => {
				tracing::debug!(?wanted, "The client asks for link notices");
				if let Some(wanted) = wanted {
					self.network.request_notices(wanted);
				}
			},
			ControlMessage::PhaseLockReport(Some(message)) => {
				self.send_phase_lock(match message {
					PhaseLockMessage::Report(report) => PhaseLockUpdate::Report(report),
					PhaseLockMessage::Release => PhaseLockUpdate::Release,
				});
			},
			ControlMessage::PhaseLockReport(None) => {
				tracing::trace!("Ignoring an unreadable display phase lock report");
			},
			ControlMessage::CursorRequest(Some(request)) => {
				tracing::debug!(?request, "The client asks for the pointer");
				self.follow_cursor_request(request).await;
			},
			ControlMessage::QtCursorMode(Some(mode)) => self.follow_qt_cursor_mode(mode).await,
			ControlMessage::PauseRequest(Some(request)) => {
				tracing::debug!(?request, "The client's request about pausing the game");
				if let Some(pause) = &mut self.pause {
					pause.asked = true;
				}
				self.follow_pause_request(request).await;
			},
			ControlMessage::KeyboardLayout(Some(layout)) => {
				tracing::debug!(?layout, "The client's keyboard layout");
				self.input.follow_keyboard(Some(layout));
			},
			ControlMessage::DisplayLuminance(Some(luminance)) => {
				if self.display != Some(luminance) {
					tracing::info!(?luminance, "The client's picture moved to another display");
					self.show_on(Some(luminance));
				}
			},
			ControlMessage::PcCommand(Some(place)) => {
				let allowed = self.authorization_rx.borrow().permissions().commands;
				self.commands.run(place, allowed);
			},
			ControlMessage::Clipboard(Some(frame)) => {
				let allowed = self.authorization_rx.borrow().permissions().clipboard;
				if let Some(clipboard) = &mut self.clipboard {
					clipboard.follow_client(frame, allowed);
				}
			},
			ControlMessage::ClockProbe(Some(probe)) => self.answer_clock_probe(probe, received).await,
			ControlMessage::ReportRequest(Some(request)) => {
				tracing::debug!(?request, "The client's statistics overlay asks for reports");
				self.reports.request(request, &self.video, received);
			},
			ControlMessage::Unknown(message_type) => {
				tracing::trace!("Ignoring unsupported control message type {message_type:#06x}");
			},
			skipped_message => {
				tracing::trace!("Skipped control message: {skipped_message:?}");
			},
		}
		false
	}

	/// Detach a client that stopped pinging.
	///
	/// Checked only once ENet has no pending event, so a ping that already
	/// arrived is credited before its sender can be expired. A detached session
	/// has no deadline, so this never repeats against an absent peer.
	async fn expire_silent_peer(&mut self) -> Result<(), ControlEnded> {
		let Some(peer_id) = self.peers.take_expired(Instant::now()) else {
			return Ok(());
		};
		tracing::info!(
			%peer_id,
			timeout_secs = self.stream_timeout.as_secs(),
			"Control peer sent no ping within the stream timeout; detaching it and retaining the session for resume"
		);
		// Graceful, so a client that was merely suspended learns the stream
		// detached; its eventual disconnect event is no longer attributed to
		// anyone.
		self.host.disconnect(peer_id, 0);
		self.detach_client().await
	}

	/// Tell the client the session ended before closing the connection.
	async fn close(mut self) {
		self.presence_tx.send_modify(|presence| {
			if std::mem::take(&mut presence.attached) {
				presence.left_at = Some(Instant::now());
			}
			presence.curtain = None;
		});
		if let Some(browser) = self.browser.take() {
			browser
				.endpoint
				.send_event(BrowserEvent::Ended("The session ended.".to_string()));
		}
		self.send_to_client(&build_termination_payload(TERMINATED_BY_HOST), "termination");
		self.host.flush().await;
		// Explicitly drop the ENet host before the delay shutdown token
		// to ensure the socket is released before wait_shutdown_complete
		// returns. Without this, the next session's control stream may
		// fail to bind to the same port.
		drop(self.host);
	}
}
