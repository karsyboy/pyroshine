//! Deterministic lifecycle tests for the session manager (STAB-001/002/003).
//!
//! A fake [`SessionBackend`] stands in for the compositor, systemd and stream
//! subsystems. Each operation can be held at a barrier or failed, every fake
//! resource is counted, fake workers register with the session exactly like
//! production workers, and the fake application unit records whether it was
//! created and stopped. No sleeps are used for ordering.

use crate::sandbox::StopError;
use crate::session::SessionKeys;
use crate::session::SessionScope;
use crate::session::capture::CapturePacing;
use crate::session::error::StreamError;
use crate::session::failure::StopCauseSlot;
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::StartLatch;
use crate::session::live_mode::ModeRequest;
use crate::session::manager::SessionOwner;
use crate::session::manager::teardown::SESSION_TEARDOWN_DEADLINE;
use crate::session::manager::transition::TransitionKind;
use moonshine_management::dto::ClientPermissions;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use super::*;
use crate::session::lifecycle::WorkerGuard;
use crate::session::stream::audio::{AudioChannels, AudioConfig};
use crate::session::stream::video::{BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat, VideoCodec};
use crate::session::{RemoteInputKey, RemoteInputKeyId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
	Initialize,
	Launch,
	Start,
	Pause,
	Resume,
	ChangeMode,
	StopApplication,
	/// The start of the application after the choice of its profile.
	LaunchChosen,
}

const ALL_OPS: [Op; 8] = [
	Op::LaunchChosen,
	Op::Initialize,
	Op::Launch,
	Op::Start,
	Op::Pause,
	Op::Resume,
	Op::ChangeMode,
	Op::StopApplication,
];

/// One operation's barrier: entry count, release flag and fault switches.
struct Gate {
	entered: watch::Sender<usize>,
	released: watch::Sender<bool>,
	hold: AtomicBool,
	fail: AtomicBool,
}

impl Gate {
	fn new() -> Self {
		Self {
			entered: watch::channel(0).0,
			released: watch::channel(false).0,
			hold: AtomicBool::new(false),
			fail: AtomicBool::new(false),
		}
	}
}

/// Counts live fake resources; each `Resource` is one socket/thread/GPU owner.
#[derive(Default)]
struct Counters {
	desktop_cleanup_failed: AtomicBool,
	resources: AtomicUsize,
	workers_started: AtomicUsize,
	unit_created: AtomicBool,
	/// Transient units systemd accepted, across all sessions.
	unit_creates: AtomicUsize,
	unit_stops: AtomicUsize,
	/// Set if a new session was initialized while an old one still owned resources.
	overlapped: AtomicBool,
	order: std::sync::Mutex<Vec<Op>>,
}

struct Resource(Arc<Counters>);

impl Resource {
	fn new(counters: &Arc<Counters>) -> Self {
		counters.resources.fetch_add(1, Ordering::SeqCst);
		Self(counters.clone())
	}
}

impl Drop for Resource {
	fn drop(&mut self) {
		self.0.resources.fetch_sub(1, Ordering::SeqCst);
	}
}

struct FakeBackend {
	gates: HashMap<Op, Gate>,
	counters: Arc<Counters>,
	/// Workers released only when this opens (models slow worker exit).
	worker_exit: watch::Sender<bool>,
	/// Stop the session right before a successful launch returns.
	stop_on_launch_return: AtomicBool,
	/// The most recent session's stop, so tests can play a failing worker.
	session_stop: std::sync::Mutex<Option<ShutdownManager<SessionShutdownReason>>>,
	/// The most recent session's stop cause slot.
	session_cause: std::sync::Mutex<Option<StopCauseSlot>>,
	/// Stopping the application records its exit as a cause, as the exit
	/// monitor does when teardown stops the unit.
	exit_on_stop: AtomicBool,
	cleanup_fails: AtomicBool,
	foreground_tx: std::sync::Mutex<Option<watch::Sender<Option<crate::session::status::ForegroundApplication>>>>,
	/// Every reconnect plan the backend ran.
	plans: std::sync::Mutex<Vec<PlanRecord>>,
	/// Every change of mode the backend ran, and whether it finds no encoder.
	modes: std::sync::Mutex<Vec<ModePlan>>,
	mode_refused: AtomicBool,
	/// Capture pacing of every first PLAY.
	start_pacing: std::sync::Mutex<Vec<CapturePacing>>,
}

/// What a reconnect plan asked the workers to do, and for which authorization.
struct PlanRecord {
	video_recreated: bool,
	audio: AudioStreamContext,
	generation: AuthorizationGeneration,
	key_id: u32,
	capture_pacing: CapturePacing,
}

struct FakeSession {
	/// The player is to choose the profile.
	chooses: bool,
	_resources: Vec<Resource>,
	stop: ShutdownManager<SessionShutdownReason>,
}

impl FakeBackend {
	fn new() -> Self {
		Self {
			gates: ALL_OPS.iter().map(|op| (*op, Gate::new())).collect(),
			counters: Arc::new(Counters::default()),
			worker_exit: watch::channel(true).0,
			stop_on_launch_return: AtomicBool::new(false),
			session_stop: std::sync::Mutex::new(None),
			session_cause: std::sync::Mutex::new(None),
			exit_on_stop: AtomicBool::new(false),
			cleanup_fails: AtomicBool::new(false),
			foreground_tx: std::sync::Mutex::new(None),
			plans: std::sync::Mutex::new(Vec::new()),
			modes: std::sync::Mutex::new(Vec::new()),
			mode_refused: AtomicBool::new(false),
			start_pacing: std::sync::Mutex::new(Vec::new()),
		}
	}

	async fn gate(&self, op: Op) -> Result<(), ()> {
		self.counters.order.lock().unwrap().push(op);
		let gate = &self.gates[&op];
		gate.entered.send_modify(|count| *count += 1);
		if gate.hold.load(Ordering::SeqCst) {
			let mut released = gate.released.subscribe();
			let _ = released.wait_for(|released| *released).await;
		}
		if gate.fail.load(Ordering::SeqCst) {
			Err(())
		} else {
			Ok(())
		}
	}

	/// Spawn a worker registered with the session like production workers.
	fn spawn_worker(&self, stop: &ShutdownManager<SessionShutdownReason>, start: Option<StartLatch>) -> Result<(), ()> {
		let guard = WorkerGuard::register(stop, SessionShutdownReason::VideoPacketHandlerStopped).map_err(drop)?;
		let resource = Resource::new(&self.counters);
		let counters = self.counters.clone();
		let stop = stop.clone();
		let mut exit = self.worker_exit.subscribe();
		let waiter = start.map(|latch| latch.waiter());
		tokio::spawn(async move {
			let _guard = guard;
			let _resource = resource;
			if let Some(waiter) = waiter
				&& waiter.wait(&stop).await.is_ok()
			{
				counters.workers_started.fetch_add(1, Ordering::SeqCst);
			}
			stop.wait_shutdown_triggered().await;
			let _ = exit.wait_for(|exit| *exit).await;
		});
		Ok(())
	}

	fn session(&self, stop: &ShutdownManager<SessionShutdownReason>, resources: usize) -> FakeSession {
		FakeSession {
			chooses: false,
			_resources: (0..resources).map(|_| Resource::new(&self.counters)).collect(),
			stop: stop.clone(),
		}
	}
}

fn injected() -> SessionFailure {
	SessionFailure::new("test_failure", "Injected test failure.")
}

impl SessionBackend for FakeBackend {
	async fn desktop_restored(&self) -> bool {
		!self.counters.desktop_cleanup_failed.load(Ordering::SeqCst)
	}
	type Initialized = FakeSession;
	type Launched = FakeSession;
	type Active = FakeSession;
	type Place = ();
	type Application = Resource;

	fn place(launched: &FakeSession) -> Option<()> {
		launched.chooses.then_some(())
	}

	async fn launch_application(
		&self,
		(): &(),
		_context: &SessionContext,
		launch_stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Resource, SessionFailure> {
		self.counters.unit_created.store(true, Ordering::SeqCst);
		self.counters.unit_creates.fetch_add(1, Ordering::SeqCst);
		let result = launch_stop.wrap_cancel(self.gate(Op::LaunchChosen)).await;
		match result {
			Ok(Ok(())) => Ok(Resource::new(&self.counters)),
			failed => {
				self.counters.unit_created.store(false, Ordering::SeqCst);
				Err(failed.map_or_else(|_| SessionFailure::cancelled(), |_| injected()))
			},
		}
	}

	async fn initialize(
		&self,
		context: SessionContext,
		stop: ShutdownManager<SessionShutdownReason>,
		cause: StopCauseSlot,
		foreground_tx: watch::Sender<Option<crate::session::status::ForegroundApplication>>,
	) -> Result<FakeSession, SessionFailure> {
		*self.session_cause.lock().unwrap() = Some(cause);
		if self.counters.resources.load(Ordering::SeqCst) != 0 || self.counters.unit_created.load(Ordering::SeqCst) {
			self.counters.overlapped.store(true, Ordering::SeqCst);
		}
		*self.session_stop.lock().unwrap() = Some(stop.clone());
		*self.foreground_tx.lock().unwrap() = Some(foreground_tx);
		// Like the gamepad thread: a worker that exists from initialization.
		self.spawn_worker(&stop, None).map_err(|()| injected())?;
		let mut session = self.session(&stop, 1);
		session.chooses = context.launch_metadata.selection.is_some();
		self.gate(Op::Initialize).await.map_err(|()| injected())?;
		Ok(session)
	}

	async fn launch(
		&self,
		session: FakeSession,
		launch_stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<FakeSession, SessionFailure> {
		if !session.chooses {
			// systemd accepted the transient unit; the start job is still running.
			self.counters.unit_created.store(true, Ordering::SeqCst);
			self.counters.unit_creates.fetch_add(1, Ordering::SeqCst);
		}
		launch_stop
			.wrap_cancel(self.gate(Op::Launch))
			.await
			.map_err(|_| SessionFailure::cancelled())?
			.map_err(|()| injected())?;
		if self.stop_on_launch_return.load(Ordering::SeqCst) {
			let _ = session.stop.trigger_shutdown(SessionShutdownReason::ApplicationStopped);
		}
		let mut launched = self.session(&session.stop, 2);
		launched.chooses = session.chooses;
		drop(session);
		Ok(launched)
	}

	async fn start(
		&self,
		session: FakeSession,
		request: StartRequest,
	) -> Result<(FakeSession, Vec<StartLatch>), StreamError> {
		self.start_pacing.lock().unwrap().push(request.capture_pacing);
		let latch = StartLatch::new();
		// Workers exist (and own resources) before the fallible step below.
		self.spawn_worker(&request.stop, Some(latch.clone()))
			.map_err(|()| FAILED)?;
		self.spawn_worker(&request.stop, Some(latch.clone()))
			.map_err(|()| FAILED)?;
		self.gate(Op::Start).await.map_err(|()| FAILED)?;
		let active = self.session(&session.stop, 3);
		drop(session);
		Ok((active, vec![latch]))
	}

	fn pause(&self, _session: &FakeSession) -> impl Future<Output = Result<(), StreamError>> + Send + 'static {
		let gate = (
			self.gates[&Op::Pause].entered.clone(),
			self.gates[&Op::Pause].released.subscribe(),
			self.gates[&Op::Pause].hold.load(Ordering::SeqCst),
			self.gates[&Op::Pause].fail.load(Ordering::SeqCst),
		);
		let counters = self.counters.clone();
		async move {
			let (entered, mut released, hold, fail) = gate;
			counters.order.lock().unwrap().push(Op::Pause);
			entered.send_modify(|count| *count += 1);
			if hold {
				let _ = released.wait_for(|released| *released).await;
			}
			if fail { Err(FAILED) } else { Ok(()) }
		}
	}

	async fn resume(&self, _session: &mut FakeSession, plan: ResumePlan) -> Result<(), StreamError> {
		assert!(matches!(plan.audio.packet_duration_ms, 5 | 10));
		self.plans.lock().unwrap().push(PlanRecord {
			video_recreated: plan.video.is_some(),
			audio: plan.audio,
			generation: plan.generation,
			key_id: plan.keys.key_id().get(),
			capture_pacing: plan.capture_pacing,
		});
		self.gate(Op::Resume).await.map_err(|()| FAILED)
	}

	async fn change_mode(&self, _session: &mut FakeSession, plan: ModePlan) -> Result<bool, StreamError> {
		self.modes.lock().unwrap().push(plan);
		self.gate(Op::ChangeMode).await.map_err(|()| FAILED)?;
		Ok(!self.mode_refused.load(Ordering::SeqCst))
	}

	async fn stop_application(&self, _unit_name: &str) -> Result<(), StopError> {
		if self.exit_on_stop.load(Ordering::SeqCst)
			&& let Some(cause) = self.session_cause.lock().unwrap().as_ref()
		{
			// Like the exit monitor seeing the application exit after SIGTERM.
			cause.record(crate::session::failure::StopCause {
				detail: "Game exited with status 143, 3 s after launch.".into(),
				hint: None,
				unexpected: true,
				reported: false,
			});
		}
		self.gate(Op::StopApplication)
			.await
			.map_err(|()| StopError::ApplicationNotStopped)?;
		self.counters.unit_created.store(false, Ordering::SeqCst);
		self.counters.unit_stops.fetch_add(1, Ordering::SeqCst);
		if self.cleanup_fails.load(Ordering::SeqCst) {
			Err(StopError::CleanupFailed)
		} else {
			Ok(())
		}
	}
}

struct Harness {
	core: SessionCore<FakeBackend>,
	shutdown: ShutdownManager<ShutdownReason>,
	client: IpAddr,
}

impl Harness {
	fn new() -> Self {
		Self::with_vrr_capture(Default::default())
	}

	fn with_vrr_capture(vrr_capture: crate::session::compositor::VrrCapture) -> Self {
		let shutdown = ShutdownManager::new();
		Self {
			core: SessionCore::new(FakeBackend::new(), shutdown.clone(), vrr_capture).unwrap(),
			shutdown,
			client: "127.0.0.1".parse().unwrap(),
		}
	}

	fn backend(&self) -> &FakeBackend {
		&self.core.backend
	}

	fn counters(&self) -> &Counters {
		&self.backend().counters
	}

	fn hold(&self, op: Op) {
		self.backend().gates[&op].hold.store(true, Ordering::SeqCst);
	}

	fn fail(&self, op: Op) {
		self.backend().gates[&op].fail.store(true, Ordering::SeqCst);
	}

	fn release(&self, op: Op) {
		self.backend().gates[&op].released.send_replace(true);
	}

	fn clear_failure(&self, op: Op) {
		self.backend().gates[&op].fail.store(false, Ordering::SeqCst);
	}

	fn session_stop(&self) -> ShutdownManager<SessionShutdownReason> {
		self.backend().session_stop.lock().unwrap().clone().unwrap()
	}

	fn calls(&self, op: Op) -> usize {
		*self.backend().gates[&op].entered.borrow()
	}

	/// Wait until `op` has been entered `count` times.
	async fn entered(&self, op: Op, count: usize) {
		let mut entered = self.backend().gates[&op].entered.subscribe();
		tokio::time::timeout(Duration::from_secs(5), entered.wait_for(|n| *n >= count))
			.await
			.unwrap_or_else(|_| panic!("{op:?} was not entered"))
			.unwrap();
	}

	async fn phase(&self) -> &'static str {
		match &self.core.inner.lock().await.lifecycle {
			Lifecycle::Idle => "idle",
			Lifecycle::Stopping(_) => "stopping",
			Lifecycle::Live(live) => match (&live.state, live.transition) {
				(_, Some(transition)) => match transition.kind {
					TransitionKind::Initialize => "initializing",
					TransitionKind::Launch => "launching",
					TransitionKind::Start => "starting",
					TransitionKind::Announce => "announcing",
					TransitionKind::Resume => "resuming",
					TransitionKind::ChangeMode => "changing",
				},
				(Some(state), None) => state.name(),
				(None, None) => panic!("state absent without a transition"),
			},
		}
	}

	async fn wait_idle(&self) {
		tokio::time::timeout(Duration::from_secs(5), async {
			loop {
				let waiter = match &self.core.inner.lock().await.lifecycle {
					Lifecycle::Idle => return,
					Lifecycle::Stopping(waiter) => Some(waiter.clone()),
					Lifecycle::Live(_) => None,
				};
				match waiter {
					Some(waiter) => {
						let _ = waiter.wait().await;
					},
					None => tokio::task::yield_now().await,
				}
			}
		})
		.await
		.expect("session did not become idle");
	}

	/// Idle and nothing owned: no resources, no workers, no application unit.
	async fn assert_released(&self) {
		assert_eq!(self.phase().await, "idle");
		assert_eq!(self.counters().resources.load(Ordering::SeqCst), 0, "resources leaked");
		assert!(
			!self.counters().unit_created.load(Ordering::SeqCst),
			"application unit leaked"
		);
		assert!(self.core.inner.lock().await.orphans.is_empty());
		assert!(self.core.get_session_context().await.is_none());
		assert!(self.core.authorize_stream(self.client).await.is_none());
	}

	async fn initialize(&self) -> Result<(), ()> {
		self.core.initialize_session(context()).await.map_err(drop)
	}

	async fn grant(&self) -> StreamAuthorization {
		self.core.authorize_stream(self.client).await.unwrap()
	}

	async fn announce(&self, grant: &StreamAuthorization) -> Result<(), SessionError> {
		self.core.set_stream_context(grant, video(), audio(), false).await
	}

	async fn launched(&self) {
		self.initialize().await.unwrap();
		self.core.launch_session().await.unwrap();
		assert_eq!(self.phase().await, "launched");
	}

	async fn active(&self) -> StreamAuthorization {
		self.launched().await;
		let grant = self.grant().await;
		self.announce(&grant).await.unwrap();
		self.core.start_session(&grant).await.unwrap();
		assert_eq!(self.phase().await, "active");
		grant
	}

	/// An active session after a client `/resume`, with ANNOUNCE done.
	async fn keys(&self) -> crate::session::keys::ActiveKeys {
		self.core.inner.lock().await.keys_tx.as_ref().unwrap().borrow().clone()
	}

	async fn resumed(&self) -> StreamAuthorization {
		self.active().await;
		self.core
			.resume_session(keys(), ResumeRequest::default(), self.client)
			.await
			.unwrap();
		let grant = self.grant().await;
		self.announce(&grant).await.unwrap();
		grant
	}
}

fn keys() -> SessionKeyData {
	keys_with_id(1)
}

fn keys_with_id(id: u32) -> SessionKeyData {
	SessionKeyData::new(RemoteInputKey::from_bytes([id as u8; 16]), RemoteInputKeyId::new(id))
}

pub(super) fn context() -> SessionContext {
	SessionContext {
		application: Default::default(),
		application_id: 1,
		launch_metadata: Default::default(),
		resolution: (1920, 1080),
		refresh_rate: 60,
		keys: SessionKeys::Keys(keys()),
		audio_channels: AudioChannels::Stereo,
		audio_channel_mask: 0x3,
		hdr: false,
		hdr_mode: None,
		output_luminance: None,
		client_ip: "127.0.0.1".parse().unwrap(),
		client_identity: None,
		options: Default::default(),
		browser: None,
	}
}

/// Each native launch and resume publishes its own client observation.
#[tokio::test]
async fn client_observation_follows_game_launch_resume_and_teardown() {
	use crate::session::auto_hdr::ClientPermission;
	use crate::session::client_observation::{FamilyHint, Field, HttpObservation, HttpPhase};
	use moonshine_management::dto::{
		ClientCompatibility, ClientFamilyPreference, ClientFamilySource, ClientProfile, DisplayLuminance,
		LuminanceSource,
	};

	let h = Harness::new();
	let launch = HttpObservation {
		phase: HttpPhase::Launch,
		paired: true,
		profile: Some(ClientProfile {
			family: ClientFamilyPreference::MacEnhanced,
			compatibility: ClientCompatibility::Foundation,
			..Default::default()
		}),
		server_info_agent: Some(FamilyHint::QtVPlus),
		agent: FamilyHint::Unknown,
		client_name: FamilyHint::Unknown,
		hdr_mode: Field::Value(1),
		vrr: Field::Absent,
		luminance_triplet: Default::default(),
		display_report: None,
		sdr_white: Field::Absent,
	};
	let mut launch_context = context();
	launch_context.client_identity = Some("mac-certificate".into());
	h.core
		.initialize_session_observed(launch_context, Some(launch))
		.await
		.unwrap();
	h.core.launch_session().await.unwrap();
	let first = h.grant().await;
	assert_eq!(
		h.core.requested_hdr(&first).await.unwrap().auto_hdr_permission,
		ClientPermission::Allow
	);
	h.announce(&first).await.unwrap();
	h.core.start_session(&first).await.unwrap();
	assert_eq!(
		h.core.lock().await.client_observation.as_ref().unwrap().family(),
		FamilyHint::QtVPlus
	);

	let status = h.core.subscribe_status();
	let initial = status.borrow().client_profile().cloned().unwrap();
	assert_eq!(initial.fingerprint.as_ref(), "mac-certificate");
	assert_eq!(initial.effective.family, Some(ClientFamilyPreference::MacEnhanced));
	assert_eq!(initial.effective.family_source, ClientFamilySource::Manual);
	assert_eq!(initial.effective.compatibility, ClientCompatibility::Foundation);

	// Saving a preference changes durable state while the authorized profile stays pinned.
	let dir = tempfile::tempdir().unwrap();
	let clients = crate::clients::ClientManager::isolated(dir.path().join("state.toml"));
	let state = clients.persistent_state();
	state.pair("same-client-id".into(), "mac-certificate".into()).unwrap();
	state.pair("same-client-id".into(), "tv-certificate".into()).unwrap();
	let standard = ClientProfile {
		auto_hdr_tuning: None,
		auto_hdr_veto: true,
		compatibility: ClientCompatibility::Standard,
		luminance: Some(DisplayLuminance::HOST_REFERENCE),
		..Default::default()
	};
	clients
		.set_settings(
			"mac-certificate",
			&moonshine_management::dto::ClientSettings {
				stream_profile: Some(standard),
				..Default::default()
			},
		)
		.unwrap();
	assert_eq!(status.borrow().client_profile(), Some(&initial));

	// A reconnect on the same address still has its own HTTP evidence.
	assert!(
		h.core
			.resume_session(
				keys(),
				ResumeRequest {
					client_identity: Some("mac-certificate".into()),
					observation: Some(HttpObservation {
						phase: HttpPhase::Resume,
						profile: Some(
							state
								.client_settings("mac-certificate")
								.unwrap()
								.stream_profile
								.unwrap_or_default()
						),
						server_info_agent: None,
						hdr_mode: Field::Value(0),
						..launch
					}),
					..Default::default()
				},
				h.client
			)
			.await
			.is_ok()
	);
	let second = h.grant().await;
	assert!(h.core.requested_hdr(&first).await.is_none());
	assert_eq!(
		h.core.requested_hdr(&second).await.unwrap().auto_hdr_permission,
		ClientPermission::Veto
	);
	assert_ne!(first.generation(), second.generation());
	let summary = h.core.lock().await.client_observation.clone().unwrap();
	assert_eq!(summary.family(), FamilyHint::Unknown);
	assert_eq!(summary.http.hdr_mode, Field::Value(0));
	let resumed = status.borrow().client_profile().cloned().unwrap();
	assert_eq!(resumed.fingerprint.as_ref(), "mac-certificate");
	assert_eq!(resumed.effective.compatibility, ClientCompatibility::Standard);
	assert!(!h.core.allows_dynamic_hdr(&second).await);
	assert_eq!(resumed.effective.family_source, ClientFamilySource::Unknown);
	assert_eq!(resumed.effective.luminance.unwrap().source, LuminanceSource::Manual);
	h.announce(&second).await.unwrap();
	h.core.start_session(&second).await.unwrap();

	h.core
		.resume_session(
			keys(),
			ResumeRequest {
				client_identity: Some("tv-certificate".into()),
				observation: Some(HttpObservation {
					phase: HttpPhase::Resume,
					profile: Some(
						state
							.client_settings("tv-certificate")
							.unwrap()
							.stream_profile
							.unwrap_or_default(),
					),
					server_info_agent: None,
					agent: FamilyHint::MoonlightApple,
					..launch
				}),
				..Default::default()
			},
			h.client,
		)
		.await
		.unwrap();
	let alternate = status.borrow().client_profile().cloned().unwrap();
	assert_eq!(alternate.fingerprint.as_ref(), "tv-certificate");
	assert_eq!(alternate.effective.compatibility, ClientCompatibility::Auto);
	assert_eq!(alternate.effective.family, Some(ClientFamilyPreference::MoonlightApple));
	assert_eq!(alternate.effective.family_source, ClientFamilySource::Detected);
	assert_eq!(alternate.effective.luminance.unwrap().source, LuminanceSource::Host);
	let third = h.grant().await;
	assert_eq!(
		h.core.requested_hdr(&third).await.unwrap().auto_hdr_permission,
		ClientPermission::Allow
	);
	h.announce(&third).await.unwrap();
	h.core.start_session(&third).await.unwrap();

	h.core.stop_session().await.unwrap();
	h.assert_released().await;
	assert!(h.core.lock().await.client_observation.is_none());
	assert!(status.borrow().client_profile().is_none());
}

#[tokio::test]
async fn requested_hdr_and_luminance_follow_the_current_native_grant() {
	use crate::session::client_observation::{FamilyHint, Field, HttpObservation, HttpPhase, LuminanceOffer};
	use moonshine_management::dto::{DisplayLuminance, DisplayLuminanceValues, LuminanceSource};

	let h = Harness::new();
	let client_limits = DisplayLuminance::try_from(DisplayLuminanceValues {
		min_nits: 0.001234,
		max_nits: 999.125,
		max_average_nits: 400.0,
	})
	.unwrap();
	let launch = HttpObservation {
		phase: HttpPhase::Launch,
		paired: false,
		profile: None,
		server_info_agent: None,
		agent: FamilyHint::Unknown,
		client_name: FamilyHint::Unknown,
		hdr_mode: Field::Value(0),
		vrr: Field::Absent,
		luminance_triplet: LuminanceOffer::Value(client_limits),
		display_report: None,
		sdr_white: Field::Absent,
	};
	h.core
		.initialize_session_observed(context(), Some(launch))
		.await
		.unwrap();
	h.core.launch_session().await.unwrap();
	let grant = h.grant().await;
	let crate::session::client_observation::HdrRequest { hdr, luminance, .. } =
		h.core.requested_hdr(&grant).await.unwrap();
	assert_eq!(hdr, Some(false));
	assert_eq!(luminance.unwrap().source, LuminanceSource::Client);
	assert_eq!(luminance.unwrap().limits, client_limits);
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();

	let request = ResumeRequest {
		observation: Some(HttpObservation {
			phase: HttpPhase::Resume,
			hdr_mode: Field::Absent,
			luminance_triplet: LuminanceOffer::Absent,
			..launch
		}),
		..ResumeRequest::default()
	};
	h.core.resume_session(keys(), request, h.client).await.unwrap();
	assert_eq!(h.core.requested_hdr(&grant).await, None);
	let crate::session::client_observation::HdrRequest { hdr, luminance, .. } =
		h.core.requested_hdr(&h.grant().await).await.unwrap();
	assert_eq!(hdr, None);
	assert_eq!(luminance.unwrap().source, LuminanceSource::Host);
	assert_eq!(luminance.unwrap().limits, DisplayLuminance::HOST_REFERENCE);
}

/// The Opus layout follows the client of each connection: the launch's
/// `surroundParams`, then each resume's own (none means the standard layouts).
#[tokio::test]
async fn requested_surround_params_follow_each_connection() {
	use crate::session::stream::audio::SurroundParams;
	let h = Harness::new();
	let mut launch = context();
	launch.launch_metadata.surround_params = "642014523".into();
	h.core.initialize_session(launch).await.unwrap();
	let webos = SurroundParams::parse("642014523").ok();
	assert_eq!(h.core.requested_surround_params().await, webos);
	h.core.launch_session().await.unwrap();
	let grant = h.grant().await;
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();

	h.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	assert_eq!(h.core.requested_surround_params().await, None);
	let request = ResumeRequest {
		surround_params: webos,
		..ResumeRequest::default()
	};
	h.core.resume_session(keys(), request, h.client).await.unwrap();
	assert_eq!(h.core.requested_surround_params().await, webos);
}

#[tokio::test]
async fn launch_metadata_survives_resume_and_negotiated_mode_changes() {
	let h = Harness::new();
	let mut launch = context();
	launch.launch_metadata = crate::session::LaunchMetadata {
		application_key: "lutris:game".into(),
		application_source: "lutris".into(),
		application_native_id: "game".into(),
		client_name: "Original client".into(),
		gcmap: 3,
		host_audio: true,
		enable_sops: true,
		surround_params: "original".into(),
		requested_hdr: None,
		selection: None,
	};
	launch.hdr_mode = Some(true);
	launch.hdr = true;
	let expected = launch.launch_metadata.clone();
	h.core.initialize_session(launch).await.unwrap();
	h.core.launch_session().await.unwrap();
	let grant = h.grant().await;
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();
	assert_eq!(h.core.get_session_context().await.unwrap().launch_metadata, expected);

	let request = ResumeRequest {
		client_identity: Some("different-client".into()),
		resolution: Some((2560, 1440)),
		refresh_rate: Some(120),
		hdr: Some(false),
		..Default::default()
	};
	h.core.resume_session(keys(), request, h.client).await.unwrap();
	let grant = h.grant().await;
	let negotiated = VideoStreamContext {
		width: 2560,
		height: 1440,
		fps: 120,
		..video()
	};
	h.core
		.set_stream_context(&grant, negotiated, audio(), false)
		.await
		.unwrap();
	h.core.start_session(&grant).await.unwrap();
	let context = h.core.get_session_context().await.unwrap();
	assert_eq!(context.resolution, (2560, 1440));
	assert_eq!(context.refresh_rate, 120);
	assert_eq!(context.hdr_mode, Some(true));
	assert_eq!(context.launch_metadata, expected);
	assert_eq!(h.counters().unit_creates.load(Ordering::SeqCst), 1);
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// With `close_after_disconnect_secs`, a session whose client stays away ends
/// with its application; one that is streamed again goes on.
#[tokio::test]
async fn a_session_whose_client_stays_away_ends() {
	use crate::session::status::{ClientPresence, LifecycleStatus};
	let patience = Duration::from_millis(200);
	let h = Harness::new();
	let (presence, seen) = watch::channel(ClientPresence::default());
	super::away::spawn_away_deadline(h.core.clone(), seen, patience);
	h.core.initialize_session(context()).await.unwrap();
	h.core.launch_session().await.unwrap();
	let grant = h.grant().await;
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();
	tokio::time::sleep(patience * 2).await;
	assert_eq!(h.phase().await, "active", "no client streamed it yet");

	let attached = |generation, attached| {
		presence.send_replace(ClientPresence {
			generation,
			attached,
			was_attached: true,
			..Default::default()
		});
	};
	attached(grant.generation(), true);
	tokio::time::sleep(patience * 2).await;
	attached(grant.generation(), false);
	tokio::time::sleep(patience / 4).await;
	h.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	let grant = h.grant().await;
	attached(grant.generation(), true);
	tokio::time::sleep(patience * 2).await;
	assert_eq!(h.phase().await, "active", "it came back in time");

	attached(grant.generation(), false);
	let mut status = h.core.subscribe_status();
	tokio::time::timeout(
		Duration::from_secs(5),
		status.wait_for(|status| status.lifecycle == LifecycleStatus::Idle),
	)
	.await
	.expect("the session ends")
	.unwrap();
	let stop = status.borrow().last_stop.clone().unwrap();
	assert_eq!(stop.reason, SessionShutdownReason::ClientStayedAway);
	assert!(stop.completed());
	h.assert_released().await;
}

/// The deadline's task sees only the newest presence. A client that came and went
/// before it looked was a client that left, too.
#[tokio::test]
async fn a_client_that_leaves_at_once_starts_the_wait() {
	use crate::session::status::{ClientPresence, LifecycleStatus};
	use std::time::Instant;
	let patience = Duration::from_millis(200);
	let h = Harness::new();
	let (presence, seen) = watch::channel(ClientPresence::default());
	super::away::spawn_away_deadline(h.core.clone(), seen, patience);
	let grant = h.active().await;
	// This runtime has one thread, and nothing here yields to the task.
	let came_and_went = |generation| {
		let attached = ClientPresence {
			generation,
			attached: true,
			was_attached: true,
			..Default::default()
		};
		presence.send_replace(attached);
		let left_at = Instant::now();
		presence.send_replace(ClientPresence {
			attached: false,
			left_at: Some(left_at),
			..attached
		});
		left_at
	};
	came_and_went(grant.generation());
	tokio::time::sleep(patience / 4).await;
	let left_at = came_and_went(grant.generation());

	let mut status = h.core.subscribe_status();
	tokio::time::timeout(
		Duration::from_secs(5),
		status.wait_for(|status| status.lifecycle == LifecycleStatus::Idle),
	)
	.await
	.expect("the session ends")
	.unwrap();
	assert!(left_at.elapsed() >= patience, "the second visit starts the wait again");
	let stop = status.borrow().last_stop.clone().unwrap();
	assert_eq!(stop.reason, SessionShutdownReason::ClientStayedAway);
	h.assert_released().await;
}

#[tokio::test]
async fn capture_pacing_follows_each_generations_vrr_request() {
	let h = Harness::new();
	let mut launch = context();
	launch.options.vrr_requested = true;
	launch.options.launch_curtain = true;
	h.core.initialize_session(launch).await.unwrap();
	h.core.launch_session().await.unwrap();
	let grant = h.grant().await;
	assert!(grant.options().vrr_requested);
	assert!(grant.options().launch_curtain && h.core.offers().await.launch_curtain);
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();
	assert_eq!(*h.backend().start_pacing.lock().unwrap(), [CapturePacing::Vrr]);

	// A standard Moonlight client resumes without `clientVrrRequested`, then
	// a VRR client resumes again. Both are unchanged-mode (fast) reconnects:
	// pacing alone never recreates the video pipeline.
	for (requested, expected) in [(false, CapturePacing::Fixed), (true, CapturePacing::Vrr)] {
		let request = ResumeRequest {
			options: crate::session::ClientOptions::with_vrr(requested),
			..ResumeRequest::default()
		};
		h.core.resume_session(keys(), request, h.client).await.unwrap();
		let grant = h.grant().await;
		assert_eq!(grant.options().vrr_requested, requested);
		assert!(!grant.options().launch_curtain, "not carried over from the launch");
		h.announce(&grant).await.unwrap();
		h.core.start_session(&grant).await.unwrap();
		let plans = h.backend().plans.lock().unwrap();
		let plan = plans.last().unwrap();
		assert_eq!(plan.capture_pacing, expected);
		assert!(!plan.video_recreated);
		assert_eq!(plan.generation, grant.generation());
	}
}

#[tokio::test]
async fn global_vrr_policy_holds_at_launch_resume_and_live_resize() {
	use crate::session::compositor::VrrCapture;

	for (global, requested_pacing) in [
		(VrrCapture::Auto, CapturePacing::Vrr),
		(VrrCapture::Off, CapturePacing::Fixed),
	] {
		let h = Harness::with_vrr_capture(global);
		let mut launch = context();
		launch.refresh_rate = 120;
		launch.options.vrr_requested = true;
		h.core.initialize_session(launch).await.unwrap();
		h.core.launch_session().await.unwrap();
		let first = h.grant().await;
		assert!(first.options().vrr_requested);
		h.announce(&first).await.unwrap();
		h.core.start_session(&first).await.unwrap();
		assert_eq!(*h.backend().start_pacing.lock().unwrap(), [requested_pacing]);

		assert_eq!(
			h.core
				.change_mode(
					first.generation(),
					ModeRequest {
						width: 1280,
						height: 720,
						fps: 90,
					}
				)
				.await,
			Ok(true)
		);
		assert_eq!(
			h.backend().modes.lock().unwrap().last().unwrap().capture_pacing,
			requested_pacing
		);

		// First resume to the original output mode, then keep it on later resumes.
		for (requested, recreate) in [(true, true), (false, false), (true, false)] {
			h.core
				.resume_session(
					keys(),
					ResumeRequest {
						options: crate::session::ClientOptions::with_vrr(requested),
						..Default::default()
					},
					h.client,
				)
				.await
				.unwrap();
			let grant = h.grant().await;
			assert_eq!(grant.options().vrr_requested, requested);
			assert_eq!(h.announce(&first).await, Err(SessionError::Replaced));
			h.announce(&grant).await.unwrap();
			h.core.start_session(&grant).await.unwrap();
			let plans = h.backend().plans.lock().unwrap();
			let plan = plans.last().unwrap();
			assert_eq!(
				plan.capture_pacing,
				if requested {
					requested_pacing
				} else {
					CapturePacing::Fixed
				}
			);
			assert_eq!(plan.video_recreated, recreate);
		}
		h.core.stop(SessionShutdownReason::UserStopped).await.unwrap();
		h.assert_released().await;
	}
}

#[tokio::test]
async fn foundation_vplus_uses_global_vrr_without_a_client_flag() {
	use crate::session::client_observation::{Field, HttpObservation, HttpPhase};
	use crate::session::compositor::VrrCapture;
	use moonshine_management::dto::{ClientCompatibility, ClientFamilyPreference, ClientProfile};

	let observation = |phase, family, compatibility, vrr| HttpObservation {
		phase,
		paired: true,
		profile: Some(ClientProfile {
			family,
			compatibility,
			..Default::default()
		}),
		server_info_agent: None,
		agent: Default::default(),
		client_name: Default::default(),
		hdr_mode: Field::Absent,
		vrr,
		luminance_triplet: Default::default(),
		display_report: None,
		sdr_white: Field::Absent,
	};
	let vplus = ClientFamilyPreference::QtVPlus;
	let foundation = ClientCompatibility::Foundation;
	for (global, pacing) in [
		(VrrCapture::Auto, CapturePacing::Vrr),
		(VrrCapture::Off, CapturePacing::Fixed),
	] {
		let h = Harness::with_vrr_capture(global);
		let mut launch = context();
		launch.client_identity = Some("vplus-certificate".into());
		h.core
			.initialize_session_observed(
				launch,
				Some(observation(HttpPhase::Launch, vplus, foundation, Field::Absent)),
			)
			.await
			.unwrap();
		h.core.launch_session().await.unwrap();
		let grant = h.grant().await;
		assert!(!grant.options().vrr_requested);
		h.announce(&grant).await.unwrap();
		h.core.start_session(&grant).await.unwrap();
		assert_eq!(*h.backend().start_pacing.lock().unwrap(), [pacing]);

		for (identity, family, compatibility, flag, expected) in [
			(Some("vplus-certificate"), vplus, foundation, Field::Absent, pacing),
			(
				Some("vplus-certificate"),
				vplus,
				foundation,
				Field::Value(0),
				CapturePacing::Fixed,
			),
			(
				Some("vplus-certificate"),
				vplus,
				ClientCompatibility::Auto,
				Field::Absent,
				pacing,
			),
			(
				Some("vplus-certificate"),
				vplus,
				ClientCompatibility::Standard,
				Field::Absent,
				CapturePacing::Fixed,
			),
			(
				Some("mac-certificate"),
				ClientFamilyPreference::MacEnhanced,
				foundation,
				Field::Absent,
				CapturePacing::Fixed,
			),
			(None, vplus, foundation, Field::Absent, CapturePacing::Fixed),
		] {
			h.core
				.resume_session(
					keys(),
					ResumeRequest {
						client_identity: identity.map(Into::into),
						observation: Some(observation(HttpPhase::Resume, family, compatibility, flag)),
						..Default::default()
					},
					h.client,
				)
				.await
				.unwrap();
			let grant = h.grant().await;
			assert!(!grant.options().vrr_requested);
			h.announce(&grant).await.unwrap();
			h.core.start_session(&grant).await.unwrap();
			assert_eq!(
				h.backend().plans.lock().unwrap().last().unwrap().capture_pacing,
				expected
			);
		}
		h.core.stop(SessionShutdownReason::UserStopped).await.unwrap();
		h.assert_released().await;
	}
}

#[tokio::test]
async fn a_client_changes_its_mode_during_the_stream() {
	let h = Harness::new();
	let grant = h.active().await;
	let mode = |width, height, fps| ModeRequest { width, height, fps };
	let negotiated = video();
	let same = mode(negotiated.width, negotiated.height, negotiated.fps);
	assert_eq!(h.core.change_mode(grant.generation(), same).await, Ok(false));
	assert_eq!(h.calls(Op::ChangeMode), 0, "nothing to do");
	let next = AuthorizationGeneration::new(grant.generation().get() + 1);
	let other = h.core.change_mode(next, mode(1280, 720, 60)).await;
	assert_eq!(other, Err(SessionError::Replaced));

	assert_eq!(
		h.core.change_mode(grant.generation(), mode(1280, 720, 90)).await,
		Ok(true)
	);
	assert_eq!(h.phase().await, "active");
	let plan = h.core.backend.modes.lock().unwrap().last().cloned().unwrap();
	assert_eq!((plan.video.width, plan.video.height, plan.video.fps), (1280, 720, 90));
	assert_eq!(plan.video.changed_fields(&negotiated), ["width", "height", "fps"]);
	assert_eq!(plan.generation, grant.generation());

	// The stream goes on in its last mode when there is no encoder for the next.
	h.core.backend.mode_refused.store(true, Ordering::SeqCst);
	assert_eq!(
		h.core.change_mode(grant.generation(), mode(8192, 8192, 60)).await,
		Ok(false)
	);
	assert_eq!(h.phase().await, "active");
	assert_eq!(
		h.core.change_mode(grant.generation(), mode(1280, 720, 90)).await,
		Ok(false)
	);
	assert_eq!(h.calls(Op::ChangeMode), 2, "1280x720 at 90 is still the current mode");

	// A client that comes back is compared with the mode that runs.
	h.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	let grant = h.grant().await;
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();
	assert!(h.core.backend.plans.lock().unwrap().last().unwrap().video_recreated);
}

/// `/resume` is accepted while the replaced client's last resize still runs.
#[tokio::test(start_paused = true)]
async fn announce_waits_for_a_live_mode_change_to_end() {
	let h = Harness::new();
	let change = hold_at(&h, Op::ChangeMode).await;
	h.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	let grant = h.grant().await;

	// A change that does not end leaves the session to a later attempt.
	let asked = tokio::time::Instant::now();
	assert_eq!(h.announce(&grant).await, Err(SessionError::Busy));
	assert_eq!(asked.elapsed(), Duration::from_secs(2));
	assert_eq!(h.phase().await, "changing");

	let (announced, ()) = tokio::join!(h.announce(&grant), async {
		tokio::time::sleep(Duration::from_millis(500)).await;
		h.release(Op::ChangeMode);
	});
	assert_eq!(announced, Ok(()));
	assert_eq!(change.await.unwrap(), Ok(()));
	h.core.start_session(&grant).await.unwrap();
	assert_eq!(h.phase().await, "active");
	assert_eq!(h.calls(Op::StopApplication), 0);
}

/// The wait holds nothing that a newer resume or a stop needs.
#[tokio::test(start_paused = true)]
async fn a_waiting_announce_gives_way_to_a_newer_resume_and_a_stop() {
	let h = Harness::new();
	let change = hold_at(&h, Op::ChangeMode).await;
	let resume = || h.core.resume_session(keys(), ResumeRequest::default(), h.client);
	resume().await.unwrap();
	let first = h.grant().await;
	let asked = tokio::time::Instant::now();
	let (replaced, resumed) = tokio::join!(h.announce(&first), async {
		tokio::time::sleep(Duration::from_millis(100)).await;
		resume().await
	});
	assert_eq!((replaced, resumed), (Err(SessionError::Replaced), Ok(())));
	let second = h.grant().await;
	let (stopped, ended) = tokio::join!(h.announce(&second), async {
		tokio::time::sleep(Duration::from_millis(100)).await;
		h.core.stop_session().await
	});
	assert!(stopped.is_err() && ended.is_ok());
	assert!(
		asked.elapsed() < Duration::from_secs(1),
		"neither waited for the change"
	);
	assert!(change.await.unwrap().is_err());
	h.assert_released().await;
}

#[tokio::test(start_paused = true)]
async fn mode_requests_settle_and_are_spaced() {
	let h = Harness::new();
	let grant = h.active().await;
	let (requests, newest) = watch::channel(None);
	let requests = Arc::new(requests);
	let follower = tokio::spawn(h.core.clone().follow_mode_requests(Arc::downgrade(&requests), newest));
	let ask = |width| {
		let request = ModeRequest {
			width,
			height: 720,
			fps: 60,
		};
		requests.send_replace(Some((
			grant.generation(),
			crate::session::live_mode::ModeChange::Full(request),
		)));
	};
	for width in [1000, 1100, 1200] {
		ask(width);
		tokio::time::sleep(Duration::from_millis(150)).await;
	}
	assert_eq!(h.calls(Op::ChangeMode), 0, "the window still moves");
	h.entered(Op::ChangeMode, 1).await;
	ask(1300);
	tokio::time::sleep(Duration::from_millis(900)).await;
	assert_eq!(h.calls(Op::ChangeMode), 1, "too soon after the last");
	tokio::time::sleep(Duration::from_millis(200)).await;
	let widths: Vec<_> = h
		.core
		.backend
		.modes
		.lock()
		.unwrap()
		.iter()
		.map(|plan| plan.video.width)
		.collect();
	assert_eq!(widths, [1200, 1300]);
	drop(requests);
	follower.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn foundation_resize_drops_departed_peers_and_preserves_a_refused_mode() {
	use crate::session::live_mode::{FoundationMode, ModeChange};
	let h = Harness::new();
	let grant = h.active().await;
	let original = h.core.get_session_context().await.unwrap();
	let (requests, newest) = watch::channel(None);
	let requests = Arc::new(requests);
	let follower = tokio::spawn(h.core.clone().follow_mode_requests(Arc::downgrade(&requests), newest));
	let (notices, mut peer) = tokio::sync::mpsc::channel(1);
	let ask = |size, notices| {
		requests.send_replace(Some((
			grant.generation(),
			ModeChange::Foundation(FoundationMode {
				size: Some(size),
				fps: None,
				notices,
			}),
		)));
	};
	h.core.backend.mode_refused.store(true, Ordering::SeqCst);
	ask((1280, 720), notices.clone());
	h.entered(Op::ChangeMode, 1).await;
	tokio::time::sleep(Duration::from_millis(300)).await;
	assert_eq!(
		h.core.get_session_context().await.unwrap().resolution,
		original.resolution
	);
	assert!(peer.try_recv().is_err(), "a refused change is not confirmed");

	ask(original.resolution, notices.clone());
	let repeated = peer.recv().await.unwrap();
	assert_eq!(repeated.size, original.resolution);
	assert_eq!(
		h.calls(Op::ChangeMode),
		1,
		"an unchanged request does not replace the encoder"
	);

	ask((1280, 720), notices);
	drop(peer);
	tokio::time::sleep(Duration::from_secs(2)).await;
	assert_eq!(h.calls(Op::ChangeMode), 1, "the request cannot outlive its peer");
	drop(requests);
	follower.await.unwrap();
}

#[tokio::test]
async fn foreground_changes_are_session_scoped_and_survive_reconnect() {
	use crate::session::status::ForegroundApplication;
	let h = Harness::new();
	let mut context = context();
	context.application.title = "Steam".into();
	h.core.initialize_session(context).await.unwrap();
	h.core.launch_session().await.unwrap();
	let grant = h.grant().await;
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();
	let mut changes = h.core.subscribe_foreground().await.unwrap();
	let sender = h.backend().foreground_tx.lock().unwrap().as_ref().unwrap().clone();
	let epoch = h.core.session_view().await.unwrap().epoch;
	for title in ["Steam", "Grim Dawn", "Grim Dawn - Running", "Steam"] {
		sender.send_replace(Some(ForegroundApplication {
			title: title.into(),
			steam: false,
			app_id: 0,
		}));
		changes.changed().await.unwrap();
		changes.borrow_and_update();
		let view = h.core.session_view().await.unwrap();
		assert_eq!(view.epoch, epoch);
		assert_eq!(view.foreground_application.unwrap().title, title);
		assert_eq!(view.application_title, "Steam");
		assert_eq!(view.application_id, 1);
	}

	// A disconnected stream retains the same session; a resume rotates only
	// its client authorization. Neither operation replaces compositor state.
	sender.send_replace(Some(ForegroundApplication {
		title: "Grim Dawn".into(),
		steam: false,
		app_id: 0,
	}));
	h.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	assert_eq!(
		h.core
			.session_view()
			.await
			.unwrap()
			.foreground_application
			.unwrap()
			.title,
		"Grim Dawn"
	);
	let grant = h.grant().await;
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();
	assert_eq!(h.core.session_view().await.unwrap().epoch, epoch);
	sender.send_replace(None);
	assert!(h.core.session_view().await.unwrap().foreground_application.is_none());

	h.core.stop(SessionShutdownReason::UserStopped).await.unwrap();
	h.wait_idle().await;
	assert!(h.core.subscribe_foreground().await.is_none());
	h.initialize().await.unwrap();
	// An old compositor's sender cannot update a replacement session.
	sender.send_replace(Some(ForegroundApplication {
		title: "Old game".into(),
		steam: false,
		app_id: 0,
	}));
	assert!(h.core.session_view().await.unwrap().foreground_application.is_none());
	h.core.stop(SessionShutdownReason::UserStopped).await.unwrap();
	h.wait_idle().await;
}

fn video() -> VideoStreamContext {
	VideoStreamContext {
		packed_chroma: false,
		pyrowave_dialect: None,
		hdr10_plus: false,
		dolby_vision: None,
		acknowledged_references: false,
		adaptive_bitrate: false,
		fec_choice: Default::default(),
		output_luminance: None,
		auto_hdr_permission: Default::default(),
		pyrowave_sdr_as_sdr: false,
		width: 1920,
		height: 1080,
		fps: 60,
		packet_size: 1392,
		bitrate: 20_000_000,
		minimum_fec_packets: 2,
		qos: true,
		format: NegotiatedVideoFormat::sdr(
			VideoCodec::H264,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			ColorRange::Limited,
		),
		max_reference_frames: 1,
		encrypt_video: false,
		capture_timing: false,
		link_mbps: 0,
		client_link_mbps: 0,
		pacing_link_mbps: 0,
		measured_pace_mbps: 0,
	}
}

fn audio() -> AudioStreamContext {
	AudioStreamContext {
		packet_duration_ms: 5,
		qos: true,
		audio_config: AudioConfig::from_channels(AudioChannels::Stereo, 0x3, true),
		encrypt_audio: false,
		listening: Default::default(),
		sound_on_pc: false,
		..Default::default()
	}
}

/// What the fake backend's injected stream failures report.
const FAILED: StreamError = StreamError::OutputMode;

/// Drive a session to the point where `op` is in flight, holding it there.
async fn hold_at(h: &Harness, op: Op) -> tokio::task::JoinHandle<Result<(), ()>> {
	h.hold(op);
	let core = h.core.clone();
	let task = match op {
		Op::Initialize => tokio::spawn(async move { core.initialize_session(context()).await.map_err(drop) }),
		Op::Launch => {
			h.initialize().await.unwrap();
			tokio::spawn(async move { core.launch_session().await.map_err(drop) })
		},
		Op::Start => {
			h.launched().await;
			let grant = h.grant().await;
			h.announce(&grant).await.unwrap();
			tokio::spawn(async move { core.start_session(&grant).await.map_err(drop) })
		},
		Op::Pause => {
			h.active().await;
			let grant = h.grant().await;
			tokio::spawn(async move {
				core.set_stream_context(&grant, video(), audio(), false)
					.await
					.map_err(drop)
			})
		},
		Op::Resume => {
			let grant = h.resumed().await;
			tokio::spawn(async move { core.start_session(&grant).await.map_err(drop) })
		},
		Op::ChangeMode => {
			let generation = h.active().await.generation();
			tokio::spawn(async move { core.change_mode(generation, OTHER_MODE).await.map(drop).map_err(drop) })
		},
		Op::StopApplication | Op::LaunchChosen => unreachable!("not a transition"),
	};
	h.entered(op, 1).await;
	task
}

const TRANSITIONS: [Op; 6] = [
	Op::Initialize,
	Op::Launch,
	Op::Start,
	Op::Pause,
	Op::Resume,
	Op::ChangeMode,
];

const OTHER_MODE: ModeRequest = ModeRequest {
	width: 1280,
	height: 720,
	fps: 90,
};

/// Every refusal names its reason, and a refused request changes nothing.
#[tokio::test]
async fn refusals_name_their_reason() {
	let h = Harness::new();
	let stranger = h.core.authorize_client_for_test(h.client).await;
	assert_eq!(h.announce(&stranger).await, Err(SessionError::NoSession));
	assert_eq!(h.core.start_session(&stranger).await, Err(SessionError::NotAnnounced));

	h.initialize().await.unwrap();
	let grant = h.grant().await;
	assert_eq!(h.announce(&grant).await, Err(SessionError::NotLaunched));
	h.core.launch_session().await.unwrap();
	assert_eq!(h.core.start_session(&grant).await, Err(SessionError::NotAnnounced));
	let invalid = VideoStreamContext { fps: 0, ..video() };
	assert!(matches!(
		h.core.set_stream_context(&grant, invalid, audio(), false).await,
		Err(SessionError::InvalidStream(_))
	));
	h.announce(&grant).await.unwrap();
	assert_eq!(h.core.start_session(&stranger).await, Err(SessionError::Replaced));
	h.core.start_session(&grant).await.unwrap();

	// The backend's own reason reaches the caller, not just "failed".
	h.fail(Op::Pause);
	assert_eq!(h.announce(&grant).await, Err(SessionError::Stream(FAILED)));
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// Full happy path, then a stop that releases everything, twice in a row.
#[tokio::test]
async fn full_lifecycle_releases_everything_and_relaunches_immediately() {
	let h = Harness::new();
	for round in 1..=2 {
		h.active().await;
		h.core.trigger_streams_start().await;
		h.core.stop_session().await.unwrap();
		h.assert_released().await;
		assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), round);
	}
	assert!(!h.counters().overlapped.load(Ordering::SeqCst));
}

/// STAB-002: stop cancels a transition at every await; the in-flight request
/// fails, teardown completes and a new session can follow immediately.
#[tokio::test]
async fn stop_cancels_every_transition_await() {
	for op in TRANSITIONS {
		let h = Harness::new();
		let task = hold_at(&h, op).await;
		assert_ne!(h.phase().await, "idle", "{op:?}: a transition must not look idle");
		h.core.stop_session().await.unwrap();
		assert!(task.await.unwrap().is_err(), "{op:?}: cancelled request must fail");
		h.assert_released().await;
		// Immediate relaunch with the barrier lifted.
		h.release(op);
		h.backend().gates[&op].hold.store(false, Ordering::SeqCst);
		h.active().await;
		h.core.stop_session().await.unwrap();
		h.assert_released().await;
		assert!(!h.counters().overlapped.load(Ordering::SeqCst), "{op:?}");
	}
}

/// STAB-002: a failure at each constructor, after earlier resources exist,
/// tears the whole session down instead of leaving partial state.
#[tokio::test]
async fn failure_of_each_transition_tears_down_deterministically() {
	for op in [Op::Initialize, Op::Launch, Op::Start, Op::Resume, Op::ChangeMode] {
		let h = Harness::new();
		h.fail(op);
		let result = match op {
			Op::Initialize => h.initialize().await,
			Op::Launch => {
				h.initialize().await.unwrap();
				h.core.launch_session().await.map_err(drop)
			},
			Op::Start => {
				h.launched().await;
				let grant = h.grant().await;
				h.announce(&grant).await.unwrap();
				h.core.start_session(&grant).await.map_err(drop)
			},
			Op::Resume => {
				let grant = h.resumed().await;
				h.core.start_session(&grant).await.map_err(drop)
			},
			Op::ChangeMode => {
				let generation = h.active().await.generation();
				h.core.change_mode(generation, OTHER_MODE).await.map(drop).map_err(drop)
			},
			_ => unreachable!(),
		};
		assert!(result.is_err(), "{op:?}");
		h.wait_idle().await;
		h.assert_released().await;
		let unit_recorded = op != Op::Initialize;
		assert_eq!(
			h.counters().unit_stops.load(Ordering::SeqCst) > 0,
			unit_recorded,
			"{op:?}"
		);
	}
}

/// STAB-002: the HTTP launch timeout drops the caller's future after systemd
/// created the unit. The manager still owns the launch; the follow-up stop
/// cancels it and stops the unit.
#[tokio::test]
async fn timeout_after_transient_unit_creation_stops_the_unit() {
	let h = Harness::new();
	h.initialize().await.unwrap();
	h.hold(Op::Launch);
	assert!(
		tokio::time::timeout(Duration::from_millis(10), h.core.launch_session())
			.await
			.is_err()
	);
	assert!(h.counters().unit_created.load(Ordering::SeqCst));
	assert_eq!(h.phase().await, "launching", "launch survives its caller");
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
	assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), 1);
}

/// The HTTP timeout/explicit stop cancels the launch before stopping its workers.
/// Keep a cleanup barrier open and verify the session's worker shutdown is not signalled.
#[tokio::test]
async fn cancelled_launch_awaits_cleanup_before_worker_shutdown() {
	let h = Harness::new();
	let launch = hold_at(&h, Op::Launch).await;
	h.hold(Op::StopApplication);
	let core = h.core.clone();
	let stopping = tokio::spawn(async move { core.stop_session().await });
	h.entered(Op::StopApplication, 1).await;
	assert!(!h.session_stop().is_shutdown_triggered());
	assert!(h.counters().resources.load(Ordering::SeqCst) > 0);
	assert_eq!(h.phase().await, "stopping");
	assert!(launch.await.unwrap().is_err());
	h.release(Op::StopApplication);
	stopping.await.unwrap().unwrap();
	h.assert_released().await;
}

/// STAB-002: an abandoned caller does not abandon the launch; it commits.
#[tokio::test]
async fn abandoned_launch_caller_still_commits() {
	let h = Harness::new();
	h.initialize().await.unwrap();
	h.hold(Op::Launch);
	let _ = tokio::time::timeout(Duration::from_millis(10), h.core.launch_session()).await;
	h.release(Op::Launch);
	tokio::time::timeout(Duration::from_secs(5), async {
		while h.phase().await != "launched" {
			tokio::task::yield_now().await;
		}
	})
	.await
	.unwrap();
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// STAB-002: duplicate PLAY and PLAY before ANNOUNCE are rejected without
/// touching the retained application or the live streams.
#[tokio::test]
async fn duplicate_and_premature_play_keep_the_application() {
	let h = Harness::new();
	h.launched().await;
	let grant = h.grant().await;
	assert!(h.core.start_session(&grant).await.is_err(), "PLAY before ANNOUNCE");
	assert_eq!(h.phase().await, "launched");
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();
	let resources = h.counters().resources.load(Ordering::SeqCst);
	assert!(h.core.start_session(&grant).await.is_err(), "duplicate PLAY");
	assert_eq!(h.phase().await, "active");
	assert_eq!(h.counters().resources.load(Ordering::SeqCst), resources);
	assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), 0);
	assert!(h.counters().unit_created.load(Ordering::SeqCst));
	// A duplicate launch is equally harmless.
	assert!(h.core.launch_session().await.is_err());
	assert_eq!(h.phase().await, "active");
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// STAB-002: PLAY racing an ANNOUNCE whose pause is still in flight cannot
/// commit; the contexts are published only after the pause barrier, so the
/// resumed epoch is never paused after it started.
#[tokio::test]
async fn concurrent_announce_and_play_are_ordered() {
	let h = Harness::new();
	h.active().await;
	h.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	let grant = h.grant().await;
	h.hold(Op::Pause);
	let announce = {
		let core = h.core.clone();
		let grant = grant.clone();
		tokio::spawn(async move { core.set_stream_context(&grant, video(), audio(), false).await })
	};
	h.entered(Op::Pause, 1).await;
	assert!(
		h.core.start_session(&grant).await.is_err(),
		"PLAY during ANNOUNCE pause"
	);
	assert_eq!(h.calls(Op::Resume), 0);
	h.release(Op::Pause);
	announce.await.unwrap().unwrap();
	h.core.start_session(&grant).await.unwrap();
	let order = h.counters().order.lock().unwrap().clone();
	let pause = order.iter().rposition(|op| *op == Op::Pause).unwrap();
	let resume = order.iter().rposition(|op| *op == Op::Resume).unwrap();
	assert!(pause < resume);
	assert_eq!(h.phase().await, "active");
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// The streams of a launch may use the picked cipher at once, so it cannot change. A resume
/// picks again, and a client that it replaced no longer can.
#[tokio::test]
async fn a_cipher_is_picked_once_for_a_launch_or_resume() {
	use crate::session::stream::cipher::SessionCipher::{Aes128Gcm, ChaCha20Poly1305};
	let h = Harness::new();
	let first = h.active().await;
	assert!(h.core.choose_ciphers(&first, ChaCha20Poly1305.into()).await);
	assert!(h.core.choose_ciphers(&first, ChaCha20Poly1305.into()).await);
	assert!(!h.core.choose_ciphers(&first, Aes128Gcm.into()).await);
	assert_eq!(h.keys().await.cipher(), ChaCha20Poly1305);
	h.core
		.resume_session(keys_with_id(2), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	let second = h.grant().await;
	assert!(
		h.core.choose_ciphers(&first, ChaCha20Poly1305.into()).await,
		"refused later"
	);
	assert_eq!(h.keys().await.cipher(), Aes128Gcm, "until the new client picks");
	assert!(h.core.choose_ciphers(&second, Aes128Gcm.into()).await);
	assert!(!h.core.choose_ciphers(&second, ChaCha20Poly1305.into()).await);
	h.core.stop_session().await.unwrap();
}

/// A LAN session can reconnect from a WAN address with encrypted RTSP and
/// media. The old plaintext epoch cannot commit after authorization rotates;
/// both media are paused before the encrypted contexts are activated.
#[tokio::test]
async fn lan_to_wan_encrypted_resume_replaces_the_plaintext_generation() {
	let h = Harness::new();
	let lan = h.active().await;
	let original = h.core.session_view().await.unwrap();
	assert!(h.core.authorize_rtsp(h.client).await.unwrap().1.is_none());
	let (mut video, mut audio) = original.streams.unwrap();
	assert!(!video.encrypt_video && !audio.encrypt_audio);
	let wan: IpAddr = "203.0.113.10".parse().unwrap();
	let keys = keys_with_id(2).with_rtsp_encryption(true);
	// Concurrent HTTP requests cannot both admit the same key.
	let (first, second) = tokio::join!(h.core.reserve_rtsp_key(&keys), h.core.reserve_rtsp_key(&keys));
	assert!(matches!(
		(first, second),
		(Ok(()), Err(RtspKeyError::Reused)) | (Err(RtspKeyError::Reused), Ok(()))
	));
	h.core
		.resume_session(keys.clone(), ResumeRequest::default(), wan)
		.await
		.unwrap();
	let (grant, active_keys) = h.core.authorize_rtsp(wan).await.unwrap();
	let active_keys = active_keys.unwrap();
	assert!(grant.generation() > lan.generation());
	assert!(h.core.authorize_rtsp(h.client).await.is_none());
	assert!(h.announce(&lan).await.is_err());
	assert!(h.core.start_session(&lan).await.is_err());
	assert!(h.core.start_session(&grant).await.is_err(), "PLAY needs a new ANNOUNCE");
	// An internal publication of an already consumed admission is rejected
	// without rotating the currently valid generation, even without HTTP.
	assert!(
		h.core
			.resume_session(keys, ResumeRequest::default(), h.client)
			.await
			.is_err()
	);
	let (current, current_keys) = h.core.authorize_rtsp(wan).await.unwrap();
	assert_eq!(current, grant);
	assert_eq!(
		current_keys.unwrap().material().generation(),
		active_keys.material().generation()
	);
	assert_eq!(h.calls(Op::Pause), 0);
	assert_eq!(h.calls(Op::Resume), 0);

	video.encrypt_video = true;
	audio.encrypt_audio = true;
	h.core.set_stream_context(&grant, video, audio, true).await.unwrap();
	assert_eq!(h.calls(Op::Pause), 1);
	h.core.start_session(&grant).await.unwrap();
	assert_eq!(h.calls(Op::Resume), 1);
	let view = h.core.session_view().await.unwrap();
	assert_eq!(view.epoch, original.epoch);
	assert_eq!(view.client_ip, wan);
	let (video, audio) = view.streams.unwrap();
	assert!(video.encrypt_video && audio.encrypt_audio);
	{
		let plans = h.backend().plans.lock().unwrap();
		assert_eq!(plans.len(), 1);
		assert!(plans[0].video_recreated && plans[0].audio.encrypt_audio);
		assert_eq!((plans[0].generation, plans[0].key_id), (grant.generation(), 2));
	}
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// Reporting follows the authenticated generation, even before reconnect PLAY,
/// while the launch context, application and session lifetime remain retained.
#[tokio::test]
async fn retained_session_reports_current_authorized_client() {
	let h = Harness::new();
	let mut grant = h.active().await;
	let original = h.core.session_view().await.unwrap();
	assert_eq!(original.client_ip, h.client);
	let resources = h.counters().resources.load(Ordering::SeqCst);
	let mut status = h.core.subscribe_status();

	// Different IP, same IP, abandoned resume, then back to the launch client.
	for (address, play) in [
		("127.0.0.2", true),
		("127.0.0.2", true),
		("127.0.0.3", false),
		("127.0.0.1", true),
	] {
		let client: IpAddr = address.parse().unwrap();
		status.borrow_and_update();
		h.core
			.resume_session(keys(), ResumeRequest::default(), client)
			.await
			.unwrap();
		assert!(status.has_changed().unwrap(), "resume must wake management reporting");
		let next = h.core.authorize_stream(client).await.unwrap();
		assert!(next.generation() > grant.generation());
		assert_eq!(next.client_ip(), client);
		assert!(!h.core.inner.lock().await.is_current(&grant));
		if client != grant.client_ip() {
			assert!(h.core.authorize_stream(grant.client_ip()).await.is_none());
		}
		let view = h.core.session_view().await.unwrap();
		assert_eq!(view.client_ip, client, "accepted resume updates reporting before PLAY");
		assert_eq!(view.epoch, original.epoch);
		assert_eq!(view.started_at, original.started_at);
		assert_eq!(h.core.get_session_context().await.unwrap().client_ip, h.client);

		assert!(h.announce(&grant).await.is_err(), "late old ANNOUNCE");
		assert!(h.core.start_session(&grant).await.is_err(), "late old PLAY");
		if play {
			h.announce(&next).await.unwrap();
			h.core.start_session(&next).await.unwrap();
		}
		assert_eq!(h.core.session_view().await.unwrap().client_ip, client);
		assert_eq!(h.core.session_view().await.unwrap().epoch, original.epoch);
		assert_eq!(h.calls(Op::Initialize), 1);
		assert_eq!(h.calls(Op::Launch), 1);
		assert_eq!(h.calls(Op::Start), 1);
		assert_eq!(h.calls(Op::StopApplication), 0);
		assert!(h.counters().unit_created.load(Ordering::SeqCst));
		assert_eq!(h.counters().resources.load(Ordering::SeqCst), resources);
		grant = next;
	}
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// `/resume` answers that nothing runs only while no session exists or the
/// session is ending, never for one that is starting or can be resumed.
#[tokio::test]
async fn nothing_to_resume_only_without_a_session_or_while_it_ends() {
	let h = Harness::new();
	let resume = || h.core.resume_session(keys(), ResumeRequest::default(), h.client);
	assert!(h.core.nothing_to_resume().await);
	assert_eq!(resume().await, Err(SessionError::NoSession));

	h.initialize().await.unwrap();
	assert!(!h.core.nothing_to_resume().await);
	assert_eq!(resume().await, Err(SessionError::Busy));

	h.core.launch_session().await.unwrap();
	assert!(!h.core.nothing_to_resume().await);
	resume().await.unwrap();

	h.hold(Op::StopApplication);
	let core = h.core.clone();
	let stopping = tokio::spawn(async move { core.stop_session().await });
	h.entered(Op::StopApplication, 1).await;
	assert_eq!(h.phase().await, "stopping");
	assert!(h.core.nothing_to_resume().await);
	assert_eq!(resume().await, Err(SessionError::NoSession));
	h.release(Op::StopApplication);
	stopping.await.unwrap().unwrap();
	assert!(h.core.nothing_to_resume().await);
	h.assert_released().await;
}

#[tokio::test]
async fn rejected_resume_preserves_reported_client_and_authorization() {
	let h = Harness::new();
	// Initialized, not yet launched: there is nothing to resume.
	h.initialize().await.unwrap();
	let grant = h.grant().await;
	let original = h.core.session_view().await.unwrap();
	let mut status = h.core.subscribe_status();
	status.borrow_and_update();
	assert!(
		h.core
			.resume_session(keys(), ResumeRequest::default(), "127.0.0.2".parse().unwrap())
			.await
			.is_err()
	);
	assert!(!status.has_changed().unwrap());
	assert_eq!(h.core.authorize_stream(h.client).await, Some(grant));
	assert!(h.core.authorize_stream("127.0.0.2".parse().unwrap()).await.is_none());
	let view = h.core.session_view().await.unwrap();
	assert_eq!(view.client_ip, original.client_ip);
	assert_eq!(view.epoch, original.epoch);
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// A client that gives up while connecting leaves the session launched with
/// no ANNOUNCE/PLAY. Its next attempt resumes, because the host reports the
/// game as running; the resume's ANNOUNCE/PLAY starts the streams with the
/// resume's keys, and the abandoned attempt can no longer start them.
#[tokio::test]
async fn resume_starts_a_launched_session_whose_client_gave_up() {
	let h = Harness::new();
	h.launched().await;
	let abandoned = h.grant().await;
	h.core
		.resume_session(keys_with_id(7), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	let grant = h.grant().await;
	assert!(grant.generation() > abandoned.generation());
	assert!(
		h.announce(&abandoned).await.is_err(),
		"the abandoned attempt was replaced"
	);
	assert_eq!(h.phase().await, "launched");
	let published = h.keys().await;
	assert_eq!(published.key_id().get(), 7);

	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();
	assert_eq!(h.phase().await, "active");
	assert_eq!(h.calls(Op::Start), 1);
	assert_eq!(h.calls(Op::Resume), 0);
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// The same while the application is still launching: the launch commits and
/// the resuming client starts the streams.
#[tokio::test]
async fn resume_during_launch_is_accepted() {
	let h = Harness::new();
	let launch = hold_at(&h, Op::Launch).await;
	let abandoned = h.grant().await;
	h.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	h.release(Op::Launch);
	launch.await.unwrap().unwrap();
	let grant = h.grant().await;
	assert!(grant.generation() > abandoned.generation());
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();
	assert_eq!(h.phase().await, "active");
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// An ANNOUNCE pause completing after another client's resume must not report
/// the old client's address or publish its pending stream contexts.
#[tokio::test]
async fn superseded_announce_cannot_restore_previous_client_address() {
	let h = Harness::new();
	let old = h.active().await;
	h.hold(Op::Pause);
	let announce = {
		let core = h.core.clone();
		let old = old.clone();
		tokio::spawn(async move { core.set_stream_context(&old, video(), audio(), false).await })
	};
	h.entered(Op::Pause, 1).await;
	let client = "127.0.0.2".parse().unwrap();
	h.core
		.resume_session(keys(), ResumeRequest::default(), client)
		.await
		.unwrap();
	assert_eq!(h.core.session_view().await.unwrap().client_ip, client);
	h.release(Op::Pause);
	assert!(announce.await.unwrap().is_err());
	assert_eq!(h.core.session_view().await.unwrap().client_ip, client);
	assert!(h.core.inner.lock().await.pending.is_none());
	let current = h.core.authorize_stream(client).await.unwrap();
	h.announce(&current).await.unwrap();
	h.core.start_session(&current).await.unwrap();
	assert_eq!(h.core.session_view().await.unwrap().client_ip, client);
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// Stale generations: contexts announced before a newer `/resume` cannot be
/// committed, and the live session is unaffected.
#[tokio::test]
async fn stale_generation_cannot_commit() {
	let h = Harness::new();
	h.active().await;
	h.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	let first = h.grant().await;
	h.announce(&first).await.unwrap();
	h.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	assert!(h.core.start_session(&first).await.is_err());
	assert!(h.announce(&first).await.is_err());
	assert_eq!(h.calls(Op::Resume), 0);
	assert_eq!(h.phase().await, "active");
	let second = h.grant().await;
	h.announce(&second).await.unwrap();
	h.core.start_session(&second).await.unwrap();
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// Stale completion: a launch that finishes as its session stops is handed to
/// that session's teardown instead of being committed.
#[tokio::test]
async fn completion_after_stop_is_released_by_teardown() {
	let h = Harness::new();
	h.initialize().await.unwrap();
	h.backend().stop_on_launch_return.store(true, Ordering::SeqCst);
	assert!(h.core.launch_session().await.is_err());
	h.wait_idle().await;
	h.assert_released().await;
	assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), 1);
}

/// STAB-003: stop completes only after delayed workers exit; meanwhile the
/// session is not idle and a replacement waits instead of overlapping.
#[tokio::test]
async fn teardown_waits_for_delayed_workers_before_replacement() {
	let h = Harness::new();
	h.active().await;
	h.backend().worker_exit.send_replace(false);
	let stop = {
		let core = h.core.clone();
		tokio::spawn(async move { core.stop_session().await })
	};
	h.entered(Op::StopApplication, 1).await;
	tokio::task::yield_now().await;
	assert_eq!(h.phase().await, "stopping");
	assert!(h.core.get_session_context().await.is_none());
	assert!(h.core.authorize_stream(h.client).await.is_none());
	assert!(
		h.counters().resources.load(Ordering::SeqCst) > 0,
		"workers still own resources"
	);
	let initialized = h.calls(Op::Initialize);
	let replacement = {
		let core = h.core.clone();
		tokio::spawn(async move { core.initialize_session(context()).await })
	};
	for _ in 0..10 {
		tokio::task::yield_now().await;
	}
	assert!(!stop.is_finished() && !replacement.is_finished());
	assert_eq!(
		h.calls(Op::Initialize),
		initialized,
		"replacement must not start before teardown"
	);
	h.backend().worker_exit.send_replace(true);
	stop.await.unwrap().unwrap();
	replacement.await.unwrap().unwrap();
	assert!(!h.counters().overlapped.load(Ordering::SeqCst));
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// STAB-003: a worker failure stops the session through the watchdog, which
/// hands over to teardown without cancelling it. This includes the control
/// worker itself exiting: client loss only detaches it, so its exit is fatal.
#[tokio::test]
async fn watchdog_triggered_cleanup_completes() {
	let h = Harness::new();
	for (round, reason) in [
		SessionShutdownReason::VideoEncoderStopped,
		SessionShutdownReason::ControlStreamStopped,
	]
	.into_iter()
	.enumerate()
	{
		h.active().await;
		let stop = h.backend().session_stop.lock().unwrap().clone().unwrap();
		stop.trigger_shutdown(reason).unwrap();
		h.wait_idle().await;
		h.assert_released().await;
		assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), round + 1, "{reason:?}");
	}
	// The next session starts normally.
	h.active().await;
	h.core.stop_session().await.unwrap();
}

/// STAB-003: the application exiting while the user cancels produces one
/// teardown, one unit stop and a successful cancel.
#[tokio::test]
async fn application_exit_during_cancel_has_one_owner() {
	let h = Harness::new();
	h.active().await;
	h.hold(Op::StopApplication);
	let cancel = {
		let core = h.core.clone();
		tokio::spawn(async move { core.stop_session().await })
	};
	h.entered(Op::StopApplication, 1).await;
	let stop = h.backend().session_stop.lock().unwrap().clone().unwrap();
	let _ = stop.trigger_shutdown(SessionShutdownReason::ApplicationStopped);
	let second_cancel = {
		let core = h.core.clone();
		tokio::spawn(async move { core.stop_session().await })
	};
	h.release(Op::StopApplication);
	cancel.await.unwrap().unwrap();
	second_cancel.await.unwrap().unwrap();
	h.assert_released().await;
	assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), 1);
}

/// STAB-001 at the manager: stop before StartB releases workers; StartB
/// before workers poll and duplicate StartB start each worker once.
#[tokio::test]
async fn start_signal_contract_through_the_manager() {
	let h = Harness::new();
	h.active().await;
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
	assert_eq!(h.counters().workers_started.load(Ordering::SeqCst), 0);

	h.active().await;
	h.core.trigger_streams_start().await;
	h.core.trigger_streams_start().await;
	tokio::time::timeout(Duration::from_secs(5), async {
		while h.counters().workers_started.load(Ordering::SeqCst) < 2 {
			tokio::task::yield_now().await;
		}
	})
	.await
	.unwrap();
	for _ in 0..10 {
		tokio::task::yield_now().await;
	}
	assert_eq!(h.counters().workers_started.load(Ordering::SeqCst), 2);
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// STAB-003: global shutdown completes only after the session's application
/// and workers have been released.
#[tokio::test]
async fn global_shutdown_includes_session_teardown() {
	let h = Harness::new();
	h.active().await;
	h.backend().worker_exit.send_replace(false);
	h.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
	h.entered(Op::StopApplication, 1).await;
	assert!(
		tokio::time::timeout(Duration::from_millis(20), h.shutdown.wait_shutdown_complete())
			.await
			.is_err()
	);
	h.backend().worker_exit.send_replace(true);
	tokio::time::timeout(Duration::from_secs(5), h.shutdown.wait_shutdown_complete())
		.await
		.unwrap();
	assert_eq!(h.core.subscribe_status().borrow().lifecycle, LifecycleStatus::Idle);
	h.assert_released().await;
	assert!(h.initialize().await.is_err(), "no new sessions during service shutdown");
}

#[tokio::test]
async fn global_shutdown_publishes_teardown_failure_before_completing() {
	let h = Harness::new();
	h.active().await;
	h.fail(Op::StopApplication);
	h.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
	let reason = tokio::time::timeout(Duration::from_secs(5), h.shutdown.wait_shutdown_complete())
		.await
		.unwrap();
	assert_eq!(reason, ShutdownReason::AppQuit);
	assert_eq!(h.core.subscribe_status().borrow().lifecycle, LifecycleStatus::Failed);
}

#[tokio::test]
async fn global_shutdown_distinguishes_cleanup_failure_from_unconfirmed_app_exit() {
	let h = Harness::new();
	h.active().await;
	h.backend().cleanup_fails.store(true, Ordering::SeqCst);
	h.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
	let reason = tokio::time::timeout(Duration::from_secs(5), h.shutdown.wait_shutdown_complete())
		.await
		.unwrap();
	assert_eq!(reason, ShutdownReason::AppQuit);
	let status = h.core.subscribe_status().borrow().clone();
	assert_eq!(status.lifecycle, LifecycleStatus::Failed);
	assert_eq!(
		status.last_stop.unwrap().failure,
		Some(TeardownFailure::ApplicationCleanupFailed)
	);
	assert!(!h.counters().unit_created.load(Ordering::SeqCst));
	assert!(h.initialize().await.is_err());
}

/// STAB-003: a worker that never exits exceeds the documented deadline. The
/// session is never reported idle, replacement is refused and the service is
/// asked to stop.
#[tokio::test(start_paused = true)]
async fn teardown_deadline_is_a_terminal_failure() {
	let h = Harness::new();
	h.active().await;
	h.backend().worker_exit.send_replace(false);
	assert!(h.core.stop_session().await.is_err());
	assert_eq!(h.phase().await, "stopping");
	assert!(h.shutdown.is_shutdown_triggered());
	assert!(h.initialize().await.is_err());
	h.backend().worker_exit.send_replace(true);
}

/// STAB-003: the application stop is bounded and does not wedge teardown.
///
/// Only the bound is asserted here. Whether an unconfirmed stop may report
/// success and Idle is the separate contract in
/// `hung_application_stop_is_not_reported_idle` (review 2026-10-05 STAB-003).
#[tokio::test(start_paused = true)]
async fn hung_application_stop_is_bounded() {
	let h = Harness::new();
	h.active().await;
	h.hold(Op::StopApplication);
	let started = tokio::time::Instant::now();
	let _ = h.core.stop_session().await;
	assert!(started.elapsed() <= SESSION_TEARDOWN_DEADLINE);
	assert_eq!(h.counters().resources.load(Ordering::SeqCst), 0);
}

// Regression tests for the findings of the 2026-10-05 review.

/// Review 2026-10-05 STAB-003: a failed application stop leaves the unit's
/// termination unverified. Teardown must not report success or Idle, and a new
/// session must not be initialized over that unresolved ownership.
#[tokio::test]
async fn failed_application_stop_is_not_reported_idle() {
	let h = Harness::new();
	let status = h.core.subscribe_status();
	h.active().await;
	h.fail(Op::StopApplication);
	let stopped = h.core.stop_session().await;
	// Recorded as the failure it is, not as a completed stop.
	assert_eq!(
		status.borrow().last_stop.clone().unwrap().failure,
		Some(crate::session::status::TeardownFailure::ApplicationNotStopped)
	);
	assert!(
		h.counters().unit_created.load(Ordering::SeqCst),
		"fixture: a failed stop leaves the fake unit live"
	);
	let phase = h.phase().await;
	assert!(
		stopped.is_err() && phase != "idle",
		"review 2026-10-05 STAB-003: teardown reported {stopped:?} and phase {phase} with a live application unit"
	);
	let replacement = h.initialize().await;
	assert!(
		replacement.is_err() || !h.counters().overlapped.load(Ordering::SeqCst),
		"review 2026-10-05 STAB-003: a new session was initialized over unresolved application ownership"
	);
}

/// Review 2026-10-05 STAB-003: the same contract when the stop never answers
/// (bus loss, a stop job outliving its wait): the bounded teardown ends in a
/// failure state, not Idle.
#[tokio::test(start_paused = true)]
async fn hung_application_stop_is_not_reported_idle() {
	let h = Harness::new();
	let status = h.core.subscribe_status();
	h.active().await;
	h.hold(Op::StopApplication);
	let stopped = h.core.stop_session().await;
	assert_eq!(
		status.borrow().last_stop.clone().unwrap().failure,
		Some(crate::session::status::TeardownFailure::ApplicationNotStopped)
	);
	let phase = h.phase().await;
	assert!(
		stopped.is_err() && phase != "idle",
		"review 2026-10-05 STAB-003: an unconfirmed application stop reported {stopped:?} and phase {phase}"
	);
	h.release(Op::StopApplication);
}

/// Review 2026-10-05 STAB-001: a reconnect PLAY whose authorization is
/// replaced by another `/resume` while its reconfiguration is in flight must
/// not commit. Either the replacing resume is refused until the transition
/// finishes, or the superseded PLAY fails and the newest grant completes.
#[tokio::test]
async fn superseded_reconnect_play_cannot_commit() {
	let h = Harness::new();
	let old = h.resumed().await;
	h.hold(Op::Resume);
	let play = {
		let core = h.core.clone();
		let old = old.clone();
		tokio::spawn(async move { core.start_session(&old).await })
	};
	h.entered(Op::Resume, 1).await;
	let replaced = h
		.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.is_ok();
	h.release(Op::Resume);
	let committed = play.await.unwrap().is_ok();
	if replaced {
		assert!(
			!committed,
			"review 2026-10-05 STAB-001: PLAY of generation {} committed after a newer /resume replaced it",
			old.generation()
		);
		let current = h.grant().await;
		assert_ne!(current.generation(), old.generation());
		h.announce(&current).await.unwrap();
		h.core.start_session(&current).await.unwrap();
	} else {
		assert!(committed, "a refused resume must leave the in-flight PLAY to finish");
	}
	assert_eq!(h.phase().await, "active");
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// Review 2026-10-05 STAB-001: every reconnect plan carries the generation
/// and keys of the PLAY that produced it, snapshotted together; a superseded
/// PLAY's plan never carries the newer resume's keys, and the replacing PLAY's
/// plan carries its own.
#[tokio::test]
async fn reconnect_plans_snapshot_generation_and_keys_together() {
	let h = Harness::new();
	h.active().await;
	h.core
		.resume_session(keys_with_id(5), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	let first = h.grant().await;
	h.announce(&first).await.unwrap();
	h.hold(Op::Resume);
	let play = {
		let core = h.core.clone();
		let first = first.clone();
		tokio::spawn(async move { core.start_session(&first).await })
	};
	h.entered(Op::Resume, 1).await;
	h.core
		.resume_session(keys_with_id(6), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	h.release(Op::Resume);
	assert!(play.await.unwrap().is_err(), "the superseded PLAY must not succeed");
	let second = h.grant().await;
	h.announce(&second).await.unwrap();
	h.core.start_session(&second).await.unwrap();
	let records: Vec<_> = h
		.backend()
		.plans
		.lock()
		.unwrap()
		.iter()
		.map(|plan| (plan.generation, plan.key_id))
		.collect();
	assert_eq!(records, vec![(first.generation(), 5), (second.generation(), 6)]);
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// A `/resume` cannot replace the authorization while the first PLAY is still
/// starting streams: there is no retained stream to resume yet. The PLAY then
/// completes normally.
#[tokio::test]
async fn resume_during_first_play_is_refused() {
	let h = Harness::new();
	let task = hold_at(&h, Op::Start).await;
	assert!(
		h.core
			.resume_session(keys(), ResumeRequest::default(), h.client)
			.await
			.is_err()
	);
	h.release(Op::Start);
	task.await.unwrap().unwrap();
	assert_eq!(h.phase().await, "active");
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// Review 2026-10-05 STAB-007: a failed ANNOUNCE pause has side effects the
/// manager cannot tell which; one subsystem may already be
/// paused. The session must not stay Active with a running-looking epoch:
/// it is handed to teardown (or, once the backend reports a finer outcome,
/// left in an explicitly defined state).
#[tokio::test]
async fn failed_announce_pause_has_a_defined_outcome() {
	let h = Harness::new();
	let grant = h.active().await;
	h.fail(Op::Pause);
	assert!(h.announce(&grant).await.is_err());
	let stop = h.backend().session_stop.lock().unwrap().clone().unwrap();
	let phase = h.phase().await;
	assert!(
		stop.is_shutdown_triggered() || phase != "active",
		"review 2026-10-05 STAB-007: failed ANNOUNCE pause left phase {phase} with no teardown"
	);
	h.wait_idle().await;
	h.assert_released().await;
}

// The fake launch has no GPU; inject the result of a desktop capability probe.
#[tokio::test]
async fn desktop_codec_rejection_does_not_pause_an_active_epoch() {
	let h = Harness::new();
	let grant = h.active().await;
	{
		let mut guard = h.core.lock().await;
		guard.live().unwrap().record.desktop_codec_mask = Some(crate::healthcheck::CODEC_H264);
	}
	// Game Mode's RTSP advertisement remains the startup mask.
	assert_eq!(
		h.core.codec_mask_for(&grant, crate::healthcheck::CODEC_HEVC).await,
		Some(crate::healthcheck::CODEC_HEVC)
	);
	let unsupported = VideoStreamContext {
		format: NegotiatedVideoFormat::sdr(
			VideoCodec::Hevc,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			ColorRange::Limited,
		),
		..video()
	};
	assert!(
		h.core
			.set_stream_context(&grant, unsupported, audio(), false)
			.await
			.is_err()
	);
	assert_eq!(h.phase().await, "active");
	assert!(!h.counters().order.lock().unwrap().contains(&Op::Pause));
	h.core.stop(SessionShutdownReason::UserStopped).await.unwrap();
	h.wait_idle().await;
	h.assert_released().await;
}

/// Review 2026-10-05 BUG-003: the first PLAY must leave one coherent output
/// mode. If the authoritative RTSP mode differs from the HTTP launch mode it
/// is either rejected before streams start or applied and published, as a
/// reconnect PLAY already does.
#[tokio::test]
async fn first_play_publishes_the_negotiated_output_mode() {
	let h = Harness::new();
	h.launched().await;
	assert_eq!(h.core.get_session_context().await.unwrap().resolution, (1920, 1080));
	let grant = h.grant().await;
	let negotiated = VideoStreamContext {
		width: 2560,
		height: 1440,
		fps: 120,
		..video()
	};
	let accepted = h
		.core
		.set_stream_context(&grant, negotiated, audio(), false)
		.await
		.is_ok()
		&& h.core.start_session(&grant).await.is_ok();
	if accepted {
		let context = h.core.get_session_context().await.unwrap();
		assert!(
			context.resolution == (2560, 1440) && context.refresh_rate == 120,
			"review 2026-10-05 BUG-003: first PLAY negotiated 2560x1440@120 but the session reports {:?}@{}",
			context.resolution,
			context.refresh_rate
		);
	}
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}

/// One point of the repeated-session settings matrix. Each [`Self::step`]
/// changes exactly one negotiated axis, so consecutive cycles differ in one
/// property (or none, for the unchanged-resume axis).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Matrix {
	large: bool,
	high_fps: bool,
	high_bitrate: bool,
	codec: usize,
	encrypt: bool,
	hdr: bool,
	yuv444: bool,
	full_range: bool,
	channels: usize,
	high_quality: bool,
	ten_ms: bool,
}

const AXES: [&str; 12] = [
	"unchanged",
	"resolution",
	"fps",
	"bitrate",
	"codec",
	"encryption",
	"dynamic range",
	"chroma",
	"audio channels",
	"audio quality",
	"packet duration",
	"sample range",
];

const CODECS: [VideoCodec; 4] = [
	VideoCodec::H264,
	VideoCodec::Hevc,
	VideoCodec::Av1,
	VideoCodec::PyroWave,
];

impl Matrix {
	fn step(mut self, axis: usize) -> Self {
		match axis {
			0 => {},
			1 => self.large ^= true,
			2 => self.high_fps ^= true,
			3 => self.high_bitrate ^= true,
			4 => self.codec = (self.codec + 1) % CODECS.len(),
			5 => self.encrypt ^= true,
			6 => self.hdr ^= true,
			7 => self.yuv444 ^= true,
			8 => self.channels = (self.channels + 1) % 3,
			9 => self.high_quality ^= true,
			10 => self.ten_ms ^= true,
			11 => self.full_range ^= true,
			_ => unreachable!(),
		}
		self
	}

	fn resolution(self) -> (u32, u32) {
		if self.large { (2560, 1440) } else { (1920, 1080) }
	}

	fn fps(self) -> u32 {
		if self.high_fps { 120 } else { 60 }
	}

	fn audio_channels(self) -> (AudioChannels, u32) {
		[
			(AudioChannels::Stereo, 0x3),
			(AudioChannels::Surround51, 0x3f),
			(AudioChannels::Surround71, 0x63f),
		][self.channels]
	}

	fn video(self) -> VideoStreamContext {
		let codec = CODECS[self.codec];
		let chroma = if self.yuv444 {
			ChromaFormat::Yuv444
		} else {
			ChromaFormat::Yuv420
		};
		let range = if self.full_range {
			ColorRange::Full
		} else {
			ColorRange::Limited
		};
		let (width, height) = self.resolution();
		VideoStreamContext {
			packed_chroma: false,
			pyrowave_sdr_as_sdr: false,
			width,
			height,
			fps: self.fps(),
			bitrate: if self.high_bitrate { 80_000_000 } else { 20_000_000 },
			format: if self.hdr {
				NegotiatedVideoFormat::hdr10(codec, chroma, range)
			} else {
				NegotiatedVideoFormat::sdr(codec, chroma, BitDepth::Eight, range)
			},
			encrypt_video: self.encrypt,
			..video()
		}
	}

	fn audio(self) -> AudioStreamContext {
		let (channels, mask) = self.audio_channels();
		AudioStreamContext {
			packet_duration_ms: if self.ten_ms { 10 } else { 5 },
			audio_config: AudioConfig::from_channels(channels, mask, self.high_quality),
			encrypt_audio: self.encrypt,
			listening: Default::default(),
			sound_on_pc: false,
			..audio()
		}
	}

	fn context(self) -> SessionContext {
		let (audio_channels, audio_channel_mask) = self.audio_channels();
		SessionContext {
			resolution: self.resolution(),
			refresh_rate: self.fps(),
			hdr: self.hdr,
			hdr_mode: None,
			output_luminance: None,
			audio_channels,
			audio_channel_mask,
			..context()
		}
	}
}

async fn workers_started(h: &Harness, count: usize) {
	tokio::time::timeout(Duration::from_secs(5), async {
		while h.counters().workers_started.load(Ordering::SeqCst) < count {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("stream workers did not start");
}

/// TEST-001: 100 complete launch → stream → stop → relaunch cycles through one
/// manager. Settings move along every negotiated axis, `StartB` is absent,
/// single or duplicated, and the stop comes from the user, the application
/// exiting or a failing worker. After every completed stop nothing remains:
/// no fake socket/thread/GPU owner, no application unit, no orphan, no stale
/// authorization, and the next initialization never overlaps old resources.
#[tokio::test]
async fn hundred_full_session_cycles_release_everything() {
	let h = Harness::new();
	let mut settings = Matrix::default();
	let mut started = 0;
	for cycle in 0..100 {
		settings = settings.step(cycle % AXES.len());
		h.core.initialize_session(settings.context()).await.unwrap();
		h.core.launch_session().await.unwrap();
		let grant = h.grant().await;
		h.core
			.set_stream_context(&grant, settings.video(), settings.audio(), false)
			.await
			.unwrap();
		h.core.start_session(&grant).await.unwrap();
		let context = h.core.get_session_context().await.unwrap();
		assert_eq!(context.resolution, settings.resolution());
		assert_eq!(context.hdr, settings.hdr);
		for _ in 0..cycle % 3 {
			h.core.trigger_streams_start().await;
		}
		if cycle % 3 != 0 {
			started += 2;
			workers_started(&h, started).await;
		}
		let stop = h.backend().session_stop.lock().unwrap().clone().unwrap();
		match (cycle / 3) % 3 {
			0 => h.core.stop_session().await.unwrap(),
			1 => {
				let _ = stop.trigger_shutdown(SessionShutdownReason::ApplicationStopped);
				h.wait_idle().await;
			},
			_ => {
				let _ = stop.trigger_shutdown(SessionShutdownReason::VideoEncoderStopped);
				h.wait_idle().await;
			},
		}
		h.assert_released().await;
		assert!(h.core.start_session(&grant).await.is_err(), "cycle {cycle}: stale PLAY");
		assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), cycle + 1);
		assert_eq!(
			h.counters().workers_started.load(Ordering::SeqCst),
			started,
			"cycle {cycle}: a worker started without StartB"
		);
	}
	assert!(!h.counters().overlapped.load(Ordering::SeqCst));
}

/// TEST-001: 100 connect → stream → disconnect → resume cycles on one retained
/// application. Each cycle is a new authenticated generation (alternating a
/// fresh and a reused key) and changes one negotiated axis or nothing. Every
/// reconnect pauses both media epochs before it resumes, recreates video only
/// when a video property changed, always commits the audio epoch, rejects the
/// previous generation, and leaves resource ownership flat.
#[tokio::test]
async fn hundred_reconnect_cycles_alternate_every_negotiated_axis() {
	let h = Harness::new();
	let mut settings = Matrix::default();
	h.core.initialize_session(settings.context()).await.unwrap();
	h.core.launch_session().await.unwrap();
	let mut previous = h.grant().await;
	h.core
		.set_stream_context(&previous, settings.video(), settings.audio(), false)
		.await
		.unwrap();
	h.core.start_session(&previous).await.unwrap();
	h.core.trigger_streams_start().await;
	workers_started(&h, 2).await;
	let resources = h.counters().resources.load(Ordering::SeqCst);
	let mut fast_resumes = 0;
	for cycle in 0..100u32 {
		let axis = cycle as usize % AXES.len();
		let next = settings.step(axis);
		let key = RemoteInputKey::from_bytes([(cycle % 2) as u8 + 1; 16]);
		h.core
			.resume_session(
				SessionKeyData::new(key, RemoteInputKeyId::new(cycle)),
				ResumeRequest::default(),
				h.client,
			)
			.await
			.unwrap();
		let grant = h.grant().await;
		assert!(
			h.core
				.set_stream_context(&previous, next.video(), next.audio(), false)
				.await
				.is_err(),
			"cycle {cycle}: the previous generation cannot announce"
		);
		let (pauses, resumes) = (h.calls(Op::Pause), h.calls(Op::Resume));
		h.core
			.set_stream_context(&grant, next.video(), next.audio(), false)
			.await
			.unwrap();
		assert_eq!(h.calls(Op::Pause), pauses + 1, "cycle {cycle}: reconnect must pause");
		h.core.start_session(&grant).await.unwrap();
		h.core.trigger_streams_start().await;
		assert_eq!(h.calls(Op::Resume), resumes + 1);
		let order = h.counters().order.lock().unwrap().clone();
		assert!(order.iter().rposition(|op| *op == Op::Pause) < order.iter().rposition(|op| *op == Op::Resume));

		let PlanRecord {
			video_recreated, audio, ..
		} = h.backend().plans.lock().unwrap().pop().unwrap();
		assert_eq!(
			video_recreated,
			settings.video() != next.video(),
			"cycle {cycle}: {} change",
			AXES[axis]
		);
		fast_resumes += usize::from(!video_recreated);
		assert_eq!(audio, next.audio(), "cycle {cycle}: audio epoch is always committed");
		assert_eq!(h.phase().await, "active");
		assert_eq!(
			h.counters().resources.load(Ordering::SeqCst),
			resources,
			"cycle {cycle}"
		);
		assert_eq!(
			h.counters().unit_stops.load(Ordering::SeqCst),
			0,
			"application retained"
		);
		let context = h.core.get_session_context().await.unwrap();
		assert_eq!(context.resolution, next.resolution());
		assert_eq!(context.refresh_rate, next.fps());
		assert_eq!(context.hdr, next.hdr);
		assert_eq!(
			(context.audio_channels, context.audio_channel_mask),
			next.audio_channels()
		);
		settings = next;
		previous = grant;
	}
	// Unchanged and audio-only reconnects keep the video pipeline.
	assert!(fast_resumes >= 30, "{fast_resumes}");
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
	assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), 1);
	assert!(!h.counters().overlapped.load(Ordering::SeqCst));
}

/// TEST-001/STAB-003: service shutdown (SIGTERM, Ctrl+C) while each transition
/// is in flight cancels it, completes the global shutdown only after the
/// session was released, and refuses later sessions.
#[tokio::test]
async fn service_shutdown_during_every_transition_completes() {
	for op in TRANSITIONS {
		let h = Harness::new();
		let task = hold_at(&h, op).await;
		h.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
		tokio::time::timeout(Duration::from_secs(5), h.shutdown.wait_shutdown_complete())
			.await
			.unwrap_or_else(|_| panic!("{op:?}: service shutdown did not complete"));
		assert!(task.await.unwrap().is_err(), "{op:?}: cancelled request must fail");
		h.assert_released().await;
		assert!(h.initialize().await.is_err(), "{op:?}");
	}
}

/// A completed session's identifiers and signals cannot reach its successor:
/// its grant can neither ANNOUNCE nor PLAY, authorization generations are
/// never reused, a late teardown request from its watchdog is a no-op, and a
/// cause recorded through its slot is never reported as the successor's.
#[tokio::test]
async fn completed_session_cannot_affect_its_successor() {
	use crate::session::failure::StopCause;
	let h = Harness::new();
	let status = h.core.subscribe_status();
	let old_grant = h.active().await;
	let old_epoch = h.core.session_view().await.unwrap().epoch;
	let old_stop = h.session_stop();
	let old_cause = h.backend().session_cause.lock().unwrap().clone().unwrap();
	h.core.stop_session().await.unwrap();
	h.assert_released().await;

	let grant = h.active().await;
	assert!(h.core.session_view().await.unwrap().epoch > old_epoch);
	assert!(
		grant.generation() > old_grant.generation(),
		"generations are never reused"
	);
	assert!(h.announce(&old_grant).await.is_err(), "stale ANNOUNCE");
	assert!(h.core.start_session(&old_grant).await.is_err(), "stale PLAY");
	{
		// The old watchdog handing a late worker failure to teardown.
		let mut guard = h.core.lock().await;
		assert!(
			h.core
				.begin_teardown(&mut guard, Some(old_epoch), SessionShutdownReason::VideoEncoderStopped)
				.is_none()
		);
	}
	let _ = old_stop.trigger_shutdown(SessionShutdownReason::VideoEncoderStopped);
	old_cause.record(StopCause {
		detail: "stale".into(),
		hint: None,
		unexpected: true,
		reported: false,
	});
	for _ in 0..10 {
		tokio::task::yield_now().await;
	}
	assert_eq!(h.phase().await, "active");
	assert_eq!(h.core.authorize_stream(h.client).await, Some(grant));
	assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), 1);

	h.core.stop_session().await.unwrap();
	let last = status.borrow().last_stop.clone().unwrap();
	assert_eq!(last.reason, SessionShutdownReason::UserStopped);
	assert_eq!(last.cause, None, "a stale cause was reported for its successor");
	h.assert_released().await;
	assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), 2);
}

/// Sessions that end every way — a user stop, several stop sources at once,
/// and a failure at each transition after the unit exists — stop every
/// application unit the backend created exactly once and release every
/// resource before the next session starts.
#[tokio::test]
async fn every_application_unit_is_stopped_exactly_once() {
	let h = Harness::new();
	for cycle in 0..36 {
		match cycle % 6 {
			0 => {
				h.active().await;
				h.core.stop_session().await.unwrap();
			},
			1 => {
				// The user stops while the application exits and an encoder fails.
				h.active().await;
				h.backend().exit_on_stop.store(true, Ordering::SeqCst);
				let stop = h.session_stop();
				let user = {
					let core = h.core.clone();
					tokio::spawn(async move { core.stop_session().await })
				};
				let _ = stop.trigger_shutdown(SessionShutdownReason::ApplicationStopped);
				let _ = stop.trigger_shutdown(SessionShutdownReason::VideoEncoderStopped);
				user.await.unwrap().unwrap();
				h.wait_idle().await;
				h.backend().exit_on_stop.store(false, Ordering::SeqCst);
			},
			2 => {
				h.fail(Op::Launch);
				h.initialize().await.unwrap();
				assert!(h.core.launch_session().await.is_err());
				h.wait_idle().await;
				h.clear_failure(Op::Launch);
			},
			3 => {
				h.fail(Op::Start);
				h.launched().await;
				let grant = h.grant().await;
				h.announce(&grant).await.unwrap();
				assert!(h.core.start_session(&grant).await.is_err());
				h.wait_idle().await;
				h.clear_failure(Op::Start);
			},
			4 => {
				// A reconnect whose reconfiguration (encoder) fails.
				let grant = h.resumed().await;
				h.fail(Op::Resume);
				assert!(h.core.start_session(&grant).await.is_err());
				h.wait_idle().await;
				h.clear_failure(Op::Resume);
			},
			_ => {
				let grant = h.active().await;
				h.fail(Op::Pause);
				assert!(h.announce(&grant).await.is_err());
				h.wait_idle().await;
				h.clear_failure(Op::Pause);
			},
		}
		h.assert_released().await;
		assert_eq!(
			h.counters().unit_stops.load(Ordering::SeqCst),
			h.counters().unit_creates.load(Ordering::SeqCst),
			"cycle {cycle}: every created unit is stopped exactly once"
		);
	}
	assert_eq!(h.counters().unit_creates.load(Ordering::SeqCst), 36);
	assert!(!h.counters().overlapped.load(Ordering::SeqCst));
}

mod status {
	use super::*;
	use crate::session::ids::AuthorizationGeneration;
	use crate::session::status::{ClientPresence, SessionPhase, derive_phase};
	use std::time::Instant;

	fn presence(generation: AuthorizationGeneration, attached: bool, was_attached: bool) -> ClientPresence {
		ClientPresence {
			generation,
			attached,
			was_attached,
			..Default::default()
		}
	}

	fn phase(status: &watch::Receiver<ManagerStatus>, presence: ClientPresence) -> SessionPhase {
		derive_phase(&status.borrow(), &presence, Instant::now(), Duration::from_secs(60))
	}

	/// The published status follows every lifecycle step, and only the
	/// current generation's attached control peer makes a session streaming.
	#[tokio::test]
	async fn status_follows_launch_streaming_resume_and_canonical_stop() {
		let h = Harness::new();
		let status = h.core.subscribe_status();
		let none = ClientPresence::default();
		assert_eq!(phase(&status, none), SessionPhase::Idle);

		let launch = hold_at(&h, Op::Launch).await;
		assert_eq!(phase(&status, none), SessionPhase::Starting);
		h.release(Op::Launch);
		launch.await.unwrap().unwrap();
		assert_eq!(phase(&status, none), SessionPhase::Starting, "launched, awaiting PLAY");

		let grant = h.grant().await;
		h.announce(&grant).await.unwrap();
		h.core.start_session(&grant).await.unwrap();
		let first = grant.generation();
		assert_eq!(phase(&status, presence(first, false, false)), SessionPhase::Starting);
		assert_eq!(phase(&status, presence(first, true, true)), SessionPhase::Streaming);
		assert_eq!(
			phase(&status, presence(first, false, true)),
			SessionPhase::ClientDisconnected,
			"client loss retains the session"
		);

		h.core
			.resume_session(keys(), ResumeRequest::default(), h.client)
			.await
			.unwrap();
		assert_eq!(phase(&status, presence(first, false, true)), SessionPhase::Reconnecting);
		let grant = h.grant().await;
		h.announce(&grant).await.unwrap();
		assert_eq!(phase(&status, presence(first, false, true)), SessionPhase::Reconnecting);
		h.core.start_session(&grant).await.unwrap();
		let second = grant.generation();
		assert_eq!(
			phase(&status, presence(second, false, false)),
			SessionPhase::Reconnecting
		);
		assert_eq!(phase(&status, presence(second, true, true)), SessionPhase::Streaming);
		// The replaced generation's peer can never report streaming.
		assert_eq!(phase(&status, presence(first, true, true)), SessionPhase::Reconnecting);

		// The canonical stop is visible while teardown stops the application.
		h.hold(Op::StopApplication);
		let core = h.core.clone();
		let stop = tokio::spawn(async move { core.stop_session().await });
		h.entered(Op::StopApplication, 1).await;
		assert_eq!(phase(&status, presence(second, true, true)), SessionPhase::Stopping);
		h.release(Op::StopApplication);
		stop.await.unwrap().unwrap();
		h.assert_released().await;
		assert_eq!(phase(&status, presence(second, false, true)), SessionPhase::Idle);
		let last = status.borrow().last_stop.clone().unwrap();
		assert_eq!(last.reason, SessionShutdownReason::UserStopped);
		assert!(last.completed());
	}

	/// A worker failure ends the session through the same teardown and is
	/// reported as an unexpected stop.
	#[tokio::test]
	async fn worker_failure_is_reported_as_the_last_stop() {
		let h = Harness::new();
		let status = h.core.subscribe_status();
		h.active().await;
		let stop = h.backend().session_stop.lock().unwrap().clone().unwrap();
		stop.trigger_shutdown(SessionShutdownReason::CompositorStopped).unwrap();
		h.wait_idle().await;
		let last = status.borrow().last_stop.clone().unwrap();
		assert_eq!(last.reason, SessionShutdownReason::CompositorStopped);
		assert_eq!(last.cause, None, "the worker did not say why");
		assert_eq!(phase(&status, ClientPresence::default()), SessionPhase::Idle);
	}

	/// A cause recorded before the stop (the application's exit status, the
	/// encoder's failure) is reported with the stop, and only the first one.
	#[tokio::test]
	async fn the_first_recorded_cause_is_reported_with_the_stop() {
		use crate::session::failure::StopCause;
		let h = Harness::new();
		let status = h.core.subscribe_status();
		h.active().await;
		let cause = h.backend().session_cause.lock().unwrap().clone().unwrap();
		let exit = StopCause {
			detail: "Game crashed (SIGSEGV, core dumped), 4 s after launch.".into(),
			hint: Some("Read its output.".into()),
			unexpected: true,
			reported: false,
		};
		cause.record(exit.clone());
		let stop = h.backend().session_stop.lock().unwrap().clone().unwrap();
		stop.trigger_shutdown(SessionShutdownReason::ApplicationStopped)
			.unwrap();
		// A consequence of the stop does not replace the cause.
		cause.record(StopCause {
			detail: "later".into(),
			hint: None,
			unexpected: false,
			reported: false,
		});
		h.wait_idle().await;
		let last = status.borrow().last_stop.clone().unwrap();
		assert_eq!(last.reason, SessionShutdownReason::ApplicationStopped);
		assert_eq!(last.cause, Some(exit));
	}

	/// Found end to end (2026-10-13): ending a session stops the application
	/// before the workers, and the exit monitor saw that exit. It is a
	/// consequence of the operator's stop, never its cause.
	#[tokio::test]
	async fn an_application_exit_caused_by_teardown_is_not_the_cause() {
		let h = Harness::new();
		let status = h.core.subscribe_status();
		h.active().await;
		h.backend().exit_on_stop.store(true, Ordering::SeqCst);
		h.core.stop_session().await.unwrap();
		let last = status.borrow().last_stop.clone().unwrap();
		assert_eq!(last.reason, SessionShutdownReason::UserStopped);
		assert_eq!(last.cause, None);
	}

	/// A failed launch is the cause of its session's stop, marked as already
	/// reported (the launch response and its problem event carry it).
	#[tokio::test]
	async fn a_failed_launch_is_the_reported_cause_of_the_stop() {
		let h = Harness::new();
		let status = h.core.subscribe_status();
		h.fail(Op::Launch);
		h.initialize().await.unwrap();
		let failure = h.core.launch_session().await.unwrap_err();
		assert_eq!(failure, injected());
		h.wait_idle().await;
		let last = status.borrow().last_stop.clone().unwrap();
		assert_eq!(last.reason, SessionShutdownReason::TransitionFailed);
		let cause = last.cause.unwrap();
		assert_eq!(cause.detail, "Injected test failure.");
		assert!(cause.reported);
		// A second launch attempt is refused with a cause, not a bare error.
		let refused = h.core.launch_session().await.unwrap_err();
		assert_eq!(refused.code, "session_cancelled");
	}

	/// A teardown past its deadline is never reported idle.
	#[tokio::test(start_paused = true)]
	async fn teardown_failure_is_an_error_phase() {
		let h = Harness::new();
		let status = h.core.subscribe_status();
		h.active().await;
		h.backend().worker_exit.send_replace(false);
		assert!(h.core.stop_session().await.is_err());
		assert_eq!(phase(&status, ClientPresence::default()), SessionPhase::Error);
		assert_eq!(
			status.borrow().last_stop.clone().unwrap().failure,
			Some(crate::session::status::TeardownFailure::DeadlineExceeded)
		);
		h.backend().worker_exit.send_replace(true);
	}
}

/// Desktop Mode launches nothing: the manager records no application unit,
/// so no teardown (user stop, reconnect, capture loss) ever stops one, and
/// the desktop's own applications are not Pyroshine's to end.
mod desktop_mode {
	use super::*;
	use crate::session::application::SessionMode;

	fn desktop_context() -> SessionContext {
		let mut context = context();
		context.application.mode = SessionMode::Desktop;
		context.application.title = "Desktop Mode".into();
		context
	}

	#[tokio::test]
	async fn browser_desktop_negotiation_is_scoped_to_the_live_probe_and_generation() {
		use crate::healthcheck::{CODEC_H264, CODEC_HEVC};
		use crate::session::browser::{BrowserEndpoint, BrowserVideoOffer};

		let h = Harness::new();
		let (endpoint, _link) = BrowserEndpoint::new();
		let mut context = desktop_context();
		context.browser = Some(endpoint.clone());
		h.core.initialize_session(context).await.unwrap();
		let grant = h.core.browser_grant(&endpoint).await.unwrap();
		h.core.launch_session_checked(Some(&grant)).await.unwrap();
		let offer = BrowserVideoOffer {
			template: video(),
			sdr: vec![
				NegotiatedVideoFormat::sdr(
					VideoCodec::Hevc,
					ChromaFormat::Yuv420,
					BitDepth::Eight,
					ColorRange::Limited,
				),
				video().format,
			],
			hdr: vec![],
			game_codecs: CODEC_HEVC,
			game_hdr: false,
		};
		assert!(h.core.select_browser_video(&grant, &offer).await.is_err());
		assert_eq!(h.core.codec_mask_for(&grant, CODEC_HEVC).await, None);
		{
			let mut guard = h.core.lock().await;
			guard.live().unwrap().record.desktop_codec_mask = Some(CODEC_H264);
		}
		assert_eq!(h.core.codec_mask_for(&grant, CODEC_HEVC).await, Some(CODEC_H264));
		let selected = h.core.select_browser_video(&grant, &offer).await.unwrap();
		assert_eq!(selected.format.codec, VideoCodec::H264);
		h.core
			.set_stream_context(&grant, selected, audio(), false)
			.await
			.unwrap();
		h.core.start_session(&grant).await.unwrap();
		h.core
			.resume_session(keys(), ResumeRequest::default(), h.client)
			.await
			.unwrap();
		let replacement = h.grant().await;
		assert!(h.core.select_browser_video(&grant, &offer).await.is_err());
		assert_eq!(h.core.codec_mask_for(&grant, CODEC_HEVC).await, None);
		assert_eq!(h.core.codec_mask_for(&replacement, CODEC_HEVC).await, Some(CODEC_H264));
		let presence = watch::channel(ClientPresence::default()).0;
		assert!(
			h.core
				.resume_session_checked(keys(), ResumeRequest::default(), h.client, Some((&grant, &presence)))
				.await
				.is_err()
		);
		h.core.stop_browser_launch(&grant).await.unwrap();
		assert_eq!(h.grant().await.generation(), replacement.generation());
		assert_eq!(h.phase().await, "active");
		assert!(!h.counters().order.lock().unwrap().contains(&Op::Pause));
		h.core.stop_session().await.unwrap();
	}

	#[tokio::test]
	async fn failed_browser_launch_cleans_up_its_own_desktop() {
		use crate::session::browser::BrowserEndpoint;

		let h = Harness::new();
		let (endpoint, _link) = BrowserEndpoint::new();
		let mut context = desktop_context();
		context.browser = Some(endpoint.clone());
		h.core.initialize_session(context).await.unwrap();
		let grant = h.core.browser_grant(&endpoint).await.unwrap();
		h.core.launch_session_checked(Some(&grant)).await.unwrap();
		h.core.stop_browser_launch(&grant).await.unwrap();
		assert_eq!(h.core.subscribe_status().borrow().lifecycle, LifecycleStatus::Idle);
		assert_eq!(h.counters().resources.load(Ordering::SeqCst), 0);
		assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), 0);
	}

	#[tokio::test]
	async fn desktop_restore_failure_releases_streaming_resources_for_game_mode() {
		let h = Harness::new();
		h.core.initialize_session(desktop_context()).await.unwrap();
		h.core.launch_session().await.unwrap();
		let epoch = match &h.core.subscribe_status().borrow().lifecycle {
			LifecycleStatus::Live(live) => live.epoch,
			_ => panic!("expected a live desktop session"),
		};
		h.backend()
			.counters
			.desktop_cleanup_failed
			.store(true, Ordering::SeqCst);
		h.core.stop_session().await.unwrap();
		let status = h.core.subscribe_status();
		assert_eq!(
			status.borrow().last_stop.as_ref().unwrap().failure,
			Some(TeardownFailure::DesktopNotRestored)
		);
		assert!(!h.core.shutdown.is_shutdown_triggered());
		assert_eq!(status.borrow().lifecycle, LifecycleStatus::Idle);
		assert_eq!(h.backend().counters.resources.load(Ordering::SeqCst), 0);
		assert_eq!(h.backend().counters.unit_stops.load(Ordering::SeqCst), 0);
		h.core.initialize_session(context()).await.unwrap();
		h.core.launch_session().await.unwrap();
		h.core.stop_desktop_if_epoch(epoch).await.unwrap();
		assert!(matches!(status.borrow().lifecycle, LifecycleStatus::Live(_)));
		h.core.stop_session().await.unwrap();
	}

	#[tokio::test]
	async fn no_application_unit_is_stopped_across_stream_reconnect_and_stop() {
		let h = Harness::new();
		h.core.initialize_session(desktop_context()).await.unwrap();
		h.core.launch_session().await.unwrap();
		let grant = h.grant().await;
		h.announce(&grant).await.unwrap();
		h.core.start_session(&grant).await.unwrap();
		// A reconnect at another resolution keeps the session.
		let request = ResumeRequest {
			resolution: Some((1280, 720)),
			refresh_rate: Some(60),
			..ResumeRequest::default()
		};
		h.core.resume_session(keys(), request, h.client).await.unwrap();
		let grant = h.grant().await;
		h.announce(&grant).await.unwrap();
		h.core.start_session(&grant).await.unwrap();
		h.core.stop_session().await.unwrap();
		assert_eq!(h.backend().counters.unit_stops.load(Ordering::SeqCst), 0);
	}

	#[tokio::test]
	async fn a_lost_desktop_capture_tears_down_with_its_cause_and_stops_no_unit() {
		use crate::session::failure::StopCause;
		let h = Harness::new();
		let status = h.core.subscribe_status();
		h.core.initialize_session(desktop_context()).await.unwrap();
		h.core.launch_session().await.unwrap();
		let grant = h.grant().await;
		h.announce(&grant).await.unwrap();
		h.core.start_session(&grant).await.unwrap();
		// The capture thread records why before its exit stops the session.
		let cause = h.backend().session_cause.lock().unwrap().clone().unwrap();
		cause.record(StopCause {
			detail: "Screen sharing was stopped on the host desktop.".into(),
			hint: None,
			unexpected: false,
			reported: false,
		});
		let stop = h.backend().session_stop.lock().unwrap().clone().unwrap();
		stop.trigger_shutdown(SessionShutdownReason::DesktopCaptureStopped)
			.unwrap();
		h.wait_idle().await;
		let last = status.borrow().last_stop.clone().unwrap();
		assert_eq!(last.reason, SessionShutdownReason::DesktopCaptureStopped);
		assert_eq!(
			last.cause.map(|cause| cause.detail).as_deref(),
			Some("Screen sharing was stopped on the host desktop.")
		);
		assert_eq!(h.backend().counters.unit_stops.load(Ordering::SeqCst), 0);
		// The next session starts normally.
		h.core.initialize_session(desktop_context()).await.unwrap();
		h.core.launch_session().await.unwrap();
		h.core.stop_session().await.unwrap();
	}
}

/// The session belongs to the client that launched or last resumed it. A client
/// limited to its own sessions cannot stop, replace or resume another's, and a
/// refusal changes nothing.
#[tokio::test]
async fn a_scoped_client_acts_only_on_its_own_session() {
	let own = |client: &str| SessionScope::OwnedBy(client.to_string());
	let resume = |client: &str, scope| ResumeRequest {
		client_identity: Some(client.to_string()),
		scope,
		..ResumeRequest::default()
	};
	let h = Harness::new();
	assert!(h.core.admits_scope(&own("a")).await, "nothing runs");
	let mut launch = context();
	launch.client_identity = Some("a".into());
	h.core.initialize_session(launch).await.unwrap();
	h.core.launch_session().await.unwrap();
	let grant = h.grant().await;

	let refused = Err(SessionError::OtherOwner);
	assert_eq!(h.core.stop_session_in_scope(&own("b")).await, refused);
	assert_eq!(
		h.core.stop_session_if_application(1, &own("b")).await,
		Err(SessionError::OtherOwner)
	);
	assert_eq!(
		h.core.resume_session(keys(), resume("b", own("b")), h.client).await,
		refused
	);
	assert_eq!(
		h.grant().await,
		grant,
		"a refused resume keeps the owner's authorization"
	);

	// A permitted takeover moves the ownership.
	h.core
		.resume_session(keys(), resume("b", SessionScope::Any), h.client)
		.await
		.unwrap();
	assert_eq!(h.core.stop_session_in_scope(&own("a")).await, refused);
	h.core
		.resume_session(keys(), resume("b", own("b")), h.client)
		.await
		.unwrap();
	h.core.stop_session_in_scope(&own("b")).await.unwrap();
	h.assert_released().await;
}

/// The client that loses its stream is told so before the other one's keys
/// apply, and learns where it went until that is settled.
#[tokio::test]
async fn a_client_makes_way_for_the_one_that_continues() {
	let h = Harness::new();
	let mut launch = context();
	launch.client_identity = Some("tv".into());
	h.core.initialize_session(launch).await.unwrap();
	h.core.launch_session().await.unwrap();
	let moved = async |client: &str| h.core.client_session(client).await.unwrap().moved.map(|moved| moved.to);
	let authorization = async || h.core.lock().await.authorization_tx.as_ref().unwrap().borrow().clone();
	assert_eq!(h.core.make_way("tv").await, Ok(false), "it is its own");
	assert_eq!(h.core.make_way("phone").await, Ok(false), "no stream yet to end");
	assert!(!authorization().await.dismissed());
	let grant = h.grant().await;
	h.announce(&grant).await.unwrap();
	h.core.start_session(&grant).await.unwrap();

	let playing = authorization().await;
	assert_eq!(h.core.make_way("phone").await, Ok(true));
	let told = authorization().await;
	assert!(told.dismissed() && told.generation() == playing.generation());
	assert_eq!(moved("tv").await, Some(Some("phone".into())), "on its way");
	assert_eq!(moved("phone").await, None);
	assert_eq!(h.core.client_session("tv").await.unwrap().owner, SessionOwner::You);

	let resume = |client: &str| ResumeRequest {
		client_identity: Some(client.into()),
		..ResumeRequest::default()
	};
	h.core.resume_session(keys(), resume("phone"), h.client).await.unwrap();
	assert!(!authorization().await.dismissed());
	assert_eq!(h.core.client_session("phone").await.unwrap().owner, SessionOwner::You);
	assert_eq!(moved("tv").await, Some(Some("phone".into())));
	// Back again, without asking first.
	h.core.resume_session(keys(), resume("tv"), h.client).await.unwrap();
	assert_eq!(
		(moved("tv").await, moved("phone").await),
		(None, Some(Some("tv".into())))
	);
	h.core.stop_session().await.unwrap();
	assert_eq!(h.core.make_way("tv").await, Err(SessionError::NoSession));
}

/// The player lifts the launch curtain, from the launch on and for all of its own
/// streams, and nobody else's.
#[tokio::test]
async fn the_launch_curtain_is_lifted_by_its_player() {
	use crate::session::status::ClientPresence;
	use crate::session::stream::control::{CurtainPhase, ShownCurtain};

	let h = Harness::new();
	let mut presence = ClientPresence::default();
	assert_eq!(h.core.lift_curtain("tv", &presence).await, Err(SessionError::NoSession));
	assert!(h.core.client_curtain("tv", &presence).await.is_none());
	let asking = |asked| crate::session::ClientOptions {
		launch_curtain: asked,
		..Default::default()
	};
	let mut launch = context();
	launch.client_identity = Some("tv".into());
	launch.options = asking(true);
	h.core.initialize_session(launch).await.unwrap();
	let shown = async |presence: &ClientPresence| {
		let curtain = h.core.client_curtain("tv", presence).await.unwrap();
		(curtain.shown.phase, curtain.revision)
	};
	let lifted = async || {
		let guard = h.core.lock().await;
		let authorization = guard.authorization_tx.as_ref().unwrap().borrow().clone();
		authorization.curtain_lifted()
	};
	assert_eq!(shown(&presence).await, (CurtainPhase::Preparing, 1));
	h.core.launch_session().await.unwrap();
	assert_eq!(shown(&presence).await, (CurtainPhase::Starting, 2));
	assert_eq!(shown(&presence).await, (CurtainPhase::Starting, 2), "no change");

	assert_eq!(
		h.core.lift_curtain("phone", &presence).await,
		Err(SessionError::OtherOwner)
	);
	assert!(!lifted().await);
	// Its stream does not run yet: it hears so once it does.
	h.core.lift_curtain("tv", &presence).await.unwrap();
	assert!(lifted().await);
	assert_eq!(shown(&presence).await, (CurtainPhase::Dismissed, 3));
	h.core.lift_curtain("tv", &presence).await.unwrap();
	assert_eq!(shown(&presence).await, (CurtainPhase::Dismissed, 3));

	let resume = async |client: &str, asked| {
		let request = ResumeRequest {
			client_identity: Some(client.into()),
			options: asking(asked),
			..ResumeRequest::default()
		};
		let grant = h.grant().await;
		h.announce(&grant).await.unwrap();
		h.core.start_session(&grant).await.unwrap();
		h.core.resume_session(keys(), request, h.client).await.unwrap();
		h.grant().await.generation()
	};
	// The next stream of the same player is not covered again, another one's is.
	resume("tv", true).await;
	assert!(lifted().await);
	assert_eq!(shown(&presence).await.0, CurtainPhase::Dismissed);
	presence.generation = resume("phone", true).await;
	assert!(!lifted().await);
	assert_eq!(shown(&presence).await.0, CurtainPhase::Starting);
	assert_eq!(
		h.core.lift_curtain("tv", &presence).await,
		Err(SessionError::OtherOwner)
	);

	// What the control stream told this generation counts, and once the application
	// was there, nothing is left to lift.
	presence.curtain = Some(ShownCurtain::new(CurtainPhase::Ready));
	assert_eq!(shown(&presence).await.0, CurtainPhase::Ready);
	h.core.lift_curtain("phone", &presence).await.unwrap();
	assert!(!lifted().await);
	let last = resume("phone", true).await;
	assert_eq!(shown(&presence).await.0, CurtainPhase::Starting, "of an older stream");
	presence = ClientPresence {
		generation: last,
		was_attached: true,
		..Default::default()
	};
	assert_eq!(shown(&presence).await.0, CurtainPhase::Ready, "its client left");
	resume("phone", false).await;
	assert_eq!(shown(&presence).await.0, CurtainPhase::Ready, "it did not ask");
}

/// A paired client may send nothing until its stored permissions are applied,
/// and a change of them stays within its authorization generation.
#[tokio::test]
async fn permissions_follow_the_session_owner() {
	let h = Harness::new();
	let mut launch = context();
	launch.client_identity = Some("a".into());
	h.core.initialize_session(launch).await.unwrap();
	h.core.launch_session().await.unwrap();
	let launched = h.grant().await;
	assert_eq!(launched.permissions(), ClientPermissions::NONE);

	let no_keyboard = ClientPermissions {
		keyboard: false,
		..ClientPermissions::ALL
	};
	let apply = |owner: &str| {
		assert_eq!(owner, "a");
		no_keyboard
	};
	h.core.refresh_permissions(apply).await;
	let applied = h.grant().await;
	assert_eq!(applied.permissions(), no_keyboard);
	assert_eq!(applied.generation(), launched.generation());

	let request = ResumeRequest {
		client_identity: Some("b".into()),
		..ResumeRequest::default()
	};
	h.core.resume_session(keys(), request, h.client).await.unwrap();
	assert_eq!(h.grant().await.permissions(), ClientPermissions::NONE);

	// A local tool or a browser has no stored permissions and no limits.
	h.core
		.resume_session(keys(), ResumeRequest::default(), h.client)
		.await
		.unwrap();
	h.core.refresh_permissions(|_| unreachable!("no paired owner")).await;
	assert_eq!(h.grant().await.permissions(), ClientPermissions::ALL);
	h.core.stop_session().await.unwrap();
}

#[tokio::test]
async fn conditional_stop_preserves_an_unrelated_application() {
	let h = Harness::new();
	h.active().await;
	assert!(
		!h.core
			.stop_session_if_application(99, &SessionScope::Any)
			.await
			.unwrap()
	);
	assert_eq!(h.core.get_session_context().await.unwrap().application_id, 1);
	assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), 0);
	assert!(h.core.stop_session_if_application(1, &SessionScope::Any).await.unwrap());
	h.assert_released().await;
	assert_eq!(h.counters().unit_stops.load(Ordering::SeqCst), 1);
	assert!(!h.core.stop_session_if_application(1, &SessionScope::Any).await.unwrap());
}

/// Sessions whose player chooses the profile first.
mod choosing {
	use super::*;
	use crate::session::application::ApplicationConfig;
	use crate::session::profile_choice::tests::selection;
	use crate::session::profile_choice::{ProfileSelection, Stage};
	use crate::session::status::{ClientPresence, LifecycleStatus};

	impl Harness {
		/// A session in which `selection` is made, streaming.
		async fn choosing(&self) -> Arc<ProfileSelection> {
			let selection = selection(&["Alex", "Sam"]);
			let mut launch = context();
			launch.launch_metadata.selection = Some(selection.clone());
			launch.application.command = vec!["steam".into(), "steam://rungameid/7001".into()];
			self.core.initialize_session(launch).await.unwrap();
			self.core.launch_session().await.unwrap();
			let grant = self.grant().await;
			self.announce(&grant).await.unwrap();
			self.core.start_session(&grant).await.unwrap();
			selection
		}

		/// Whether the player still chooses, and the session's profile.
		async fn profile(&self) -> (bool, Option<String>) {
			let view = self.core.session_view().await.unwrap();
			let status = self.core.subscribe_status().borrow().clone();
			let LifecycleStatus::Live(live) = status.lifecycle else {
				panic!()
			};
			assert_eq!(
				(live.choosing, &live.profile),
				(view.choosing, &view.profile),
				"followers hear of it"
			);
			(view.choosing, view.profile)
		}
	}

	fn in_alex() -> ApplicationConfig {
		ApplicationConfig {
			command: vec!["steam".into(), "steam://rungameid/7001".into()],
			profile: Some("alex".into()),
			..Default::default()
		}
	}

	#[tokio::test]
	async fn the_application_starts_in_the_running_session() {
		let h = Harness::new();
		let selection = h.choosing().await;
		assert_eq!(h.calls(Op::LaunchChosen), 0);
		assert!(!h.counters().unit_created.load(Ordering::SeqCst), "nothing runs");
		assert_eq!(h.profile().await, (true, None));
		let steam = h.core.subscribe_steam_game().await.unwrap();
		assert_eq!(*steam.borrow(), None);

		h.core.launch_chosen(selection.clone(), in_alex()).await.unwrap();
		assert!(matches!(*selection.stage().borrow(), Stage::Starting(_)));
		assert_eq!(h.profile().await, (false, Some("alex".into())));
		assert!(steam.borrow().is_some(), "its game is followed from now on");
		assert_eq!(h.phase().await, "active");
		let again = h.core.launch_chosen(selection.clone(), in_alex()).await;
		assert!(again.is_err(), "there is nothing to choose any more");
		h.core.end_selection(&selection, None).await;
		assert_eq!(h.phase().await, "active");
		h.core.stop_session().await.unwrap();
		h.assert_released().await;
	}

	#[tokio::test]
	async fn after_a_failure_nothing_runs_and_the_choice_is_open_again() {
		let h = Harness::new();
		let selection = h.choosing().await;
		h.fail(Op::LaunchChosen);
		let failure = h.core.launch_chosen(selection.clone(), in_alex()).await.unwrap_err();
		assert_eq!(failure.code, "test_failure");
		assert_eq!(h.profile().await, (true, None));
		h.clear_failure(Op::LaunchChosen);
		h.core.launch_chosen(selection, in_alex()).await.unwrap();
		assert_eq!(h.profile().await, (false, Some("alex".into())));
		h.core.stop_session().await.unwrap();
		h.assert_released().await;
	}

	/// The profile is the session's from the moment on in which it is chosen, so that nobody empties it.
	#[tokio::test]
	async fn a_stop_ends_a_start_that_is_under_way() {
		let h = Harness::new();
		let selection = h.choosing().await;
		h.hold(Op::LaunchChosen);
		let core = h.core.clone();
		let chosen = selection.clone();
		let starting = tokio::spawn(async move { core.launch_chosen(chosen, in_alex()).await });
		h.entered(Op::LaunchChosen, 1).await;
		assert_eq!(h.profile().await, (true, Some("alex".into())));
		let busy = h.core.launch_chosen(selection.clone(), in_alex()).await.unwrap_err();
		assert_eq!(busy.code, "session_busy");
		h.core.end_selection(&selection, Some("Nobody chose.")).await;
		assert_eq!(starting.await.unwrap().unwrap_err(), SessionFailure::cancelled());
		h.assert_released().await;
		let stop = h.core.subscribe_status().borrow().last_stop.clone().unwrap();
		assert_eq!(stop.reason, SessionShutdownReason::UserStopped);
		assert_eq!(stop.cause.unwrap().detail, "Nobody chose.");
		assert_eq!(stop.failure, None);
	}

	/// The start succeeds at the moment at which the session is stopped.
	#[tokio::test]
	async fn an_application_that_started_too_late_is_stopped() {
		let h = Harness::new();
		let selection = h.choosing().await;
		h.hold(Op::LaunchChosen);
		let core = h.core.clone();
		let starting = tokio::spawn(async move { core.launch_chosen(selection, in_alex()).await });
		h.entered(Op::LaunchChosen, 1).await;
		let stop = h.session_stop();
		let guard = h.core.inner.lock().await;
		h.release(Op::LaunchChosen);
		tokio::time::sleep(Duration::from_millis(20)).await;
		let _ = stop.trigger_shutdown(SessionShutdownReason::CompositorStopped);
		drop(guard);
		assert_eq!(starting.await.unwrap().unwrap_err(), SessionFailure::cancelled());
		h.wait_idle().await;
		h.assert_released().await;
	}

	#[tokio::test(start_paused = true)]
	async fn a_client_that_stays_away_leaves_the_selection() {
		let h = Harness::new();
		let selection = h.choosing().await;
		let generation = h.grant().await.generation();
		let presence = |attached| ClientPresence {
			generation,
			attached,
			was_attached: true,
			left_at: (!attached).then(|| tokio::time::Instant::now().into_std()),
			..Default::default()
		};
		let (sender, receiver) = watch::channel(presence(true));
		let core = h.core.clone();
		let asked = selection.clone();
		let answer = tokio::spawn(async move { core.await_answer(&asked, receiver).await });
		tokio::time::sleep(Duration::from_secs(60)).await;
		assert!(!answer.is_finished(), "it streams");
		sender.send_replace(presence(false));
		tokio::time::sleep(Duration::from_secs(5)).await;
		sender.send_replace(presence(true));
		tokio::time::sleep(Duration::from_secs(60)).await;
		assert!(!answer.is_finished(), "it came back");
		sender.send_replace(presence(false));
		let answer = tokio::time::timeout(Duration::from_secs(30), answer).await;
		use crate::session::profile_choice::Answer;
		assert_eq!(answer.unwrap().unwrap(), Some(Answer::Nobody));

		h.core.stop_session().await.unwrap();
		assert_eq!(h.core.await_answer(&selection, sender.subscribe()).await, None);
	}
}

#[tokio::test]
async fn dynamic_hdr_announce_replays_only_the_current_accepted_offer() {
	use crate::session::dynamic_hdr::{AcceptedAnnounce, Fallback, Format, Selection};

	let h = Harness::new();
	let first = h.active().await;
	let second_peer = "127.0.0.2".parse().unwrap();
	h.core
		.resume_session(keys(), ResumeRequest::default(), second_peer)
		.await
		.unwrap();
	let grant = h.core.authorize_stream(second_peer).await.unwrap();
	let accepted = AcceptedAnnounce {
		body: [1; 32],
		peer: second_peer,
		base: video().format,
		selection: Selection {
			format: Format::Base,
			fallback: Some(Fallback::EncoderUnsupported),
		},
	};
	h.hold(Op::Pause);
	let pending = {
		let core = h.core.clone();
		let grant = grant.clone();
		tokio::spawn(async move {
			core.commit_stream_context(&grant, video(), audio(), false, Some(accepted))
				.await
		})
	};
	h.entered(Op::Pause, 1).await;
	assert_eq!(h.core.cached_announce(&grant, accepted.body).await, None);
	assert!(h.core.start_session(&grant).await.is_err());
	let changed = AcceptedAnnounce {
		body: [2; 32],
		selection: Selection::default(),
		..accepted
	};
	assert_eq!(
		h.core
			.commit_stream_context(&grant, video(), audio(), false, Some(changed))
			.await,
		Err(SessionError::Busy)
	);
	h.release(Op::Pause);
	assert_eq!(pending.await.unwrap().unwrap(), Some(accepted));
	assert_eq!(h.core.cached_announce(&first, accepted.body).await, None);
	assert_eq!(h.core.cached_announce(&grant, accepted.body).await, Some(accepted));
	h.core.start_session(&grant).await.unwrap();

	let pauses = h.calls(Op::Pause);
	assert_eq!(
		h.core
			.commit_stream_context(&grant, video(), audio(), false, Some(accepted))
			.await
			.unwrap(),
		Some(accepted)
	);
	assert_eq!(h.calls(Op::Pause), pauses, "a retry after PLAY does not pause media");
	let mut invalid = video();
	invalid.fps = 0;
	assert!(
		h.core
			.commit_stream_context(&grant, invalid, audio(), false, Some(changed))
			.await
			.is_err()
	);
	assert_eq!(h.core.cached_announce(&grant, accepted.body).await, Some(accepted));

	h.core
		.resume_session(keys(), ResumeRequest::default(), second_peer)
		.await
		.unwrap();
	let next = h.core.authorize_stream(second_peer).await.unwrap();
	assert_eq!(h.core.cached_announce(&grant, accepted.body).await, None);
	assert_eq!(h.core.cached_announce(&next, accepted.body).await, None);
	h.core.set_stream_context(&next, video(), audio(), false).await.unwrap();
	h.core.start_session(&next).await.unwrap();
	assert_eq!(h.core.cached_announce(&next, changed.body).await, None);
	h.core.stop_session().await.unwrap();
	h.assert_released().await;
}
