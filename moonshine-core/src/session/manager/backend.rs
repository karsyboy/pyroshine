//! The resource-owning seam behind the manager's transitions.

use crate::sandbox::StopError;
use crate::session::AuthorizationReceiver;
use crate::session::SessionContext;
use crate::session::authorization::ClientMover;
use crate::session::capture::CapturePacing;
use crate::session::error::StreamError;
use crate::session::failure::{SessionFailure, StopCauseSlot};
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::StartLatch;
use crate::session::live_mode::ModeRequests;
use crate::session::pause::GamePause;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::control::LaunchProgress;
use crate::session::stream::video::VideoStreamContext;
use async_shutdown::ShutdownManager;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::watch;

use super::SessionShutdownReason;

/// Inputs for spawning the stream workers of a launched session.
///
/// `generation` is the authorization the PLAY was accepted under. Workers
/// activate their first media epoch for exactly this generation; delivery
/// stops as soon as a later `/resume` replaces it.
pub(crate) struct StartRequest {
	pub video: VideoStreamContext,
	pub audio: AudioStreamContext,
	/// Capture pacing resolved for `generation`.
	pub capture_pacing: CapturePacing,
	pub generation: AuthorizationGeneration,
	pub authorization_rx: AuthorizationReceiver,
	pub mover: ClientMover,
	pub launch: LaunchProgress,
	/// Where the client's requests for another mode go.
	pub mode_requests: ModeRequests,
	/// `None` when the session launches no application.
	pub pause: Option<Arc<GamePause>>,
	pub stop: ShutdownManager<SessionShutdownReason>,
}

/// Every reconnect resets both media epochs. `video: None` retains the costly
/// pipeline and resets counters + IDR; audio always commits its negotiated context.
///
/// The plan is an immutable snapshot taken under the manager lock when PLAY is
/// accepted: the authorization generation and the keys published for it. A
/// newer `/resume` during the reconfiguration cannot mix its keys or
/// generation into this epoch, and the epoch it activates cannot deliver
/// media once that generation is no longer current.
#[derive(Debug)]
pub(crate) struct ResumePlan {
	pub video: Option<VideoStreamContext>,
	pub audio: AudioStreamContext,
	/// Capture pacing resolved for the resuming client. Applied on both
	/// paths: a pacing change alone never recreates the video pipeline.
	pub capture_pacing: CapturePacing,
	pub generation: AuthorizationGeneration,
	pub keys: crate::session::keys::ActiveKeys,
}

/// Another size or frame rate for the client that is playing.
#[derive(Clone, Debug)]
pub(crate) struct ModePlan {
	pub foundation: Option<crate::session::live_mode::FoundationMode>,
	pub video: VideoStreamContext,
	pub capture_pacing: CapturePacing,
	pub generation: AuthorizationGeneration,
}

/// The resource-owning work behind each manager transition.
///
/// The manager decides *whether* and *when* a transition may run and owns its
/// result; implementations only create, change or release resources. Each
/// future may be cancelled at any await by a session stop: implementations
/// must leave anything they created either inside a returned value or owned by
/// a registered session worker. The application unit is the exception: the
/// manager records it before `launch` and always stops it during teardown.
pub(crate) trait SessionBackend: Send + Sync + 'static {
	type Initialized: Send + 'static;
	type Launched: Send + 'static;
	type Active: Send + 'static;
	/// Where an application starts in a launched session.
	type Place: Send + Sync + 'static;
	/// One that was started there. Dropping it only lets go of it.
	type Application: Send + 'static;

	/// `cause` is the session's [`StopCauseSlot`]: workers that end the
	/// session record why there.
	fn initialize(
		&self,
		context: SessionContext,
		stop: ShutdownManager<SessionShutdownReason>,
		cause: StopCauseSlot,
		foreground_tx: watch::Sender<Option<crate::session::status::ForegroundApplication>>,
	) -> impl Future<Output = Result<Self::Initialized, SessionFailure>> + Send;

	/// Game Mode cancellation stops preparation and awaits its cleanup while capture is alive.
	fn launch(
		&self,
		session: Self::Initialized,
		launch_stop: ShutdownManager<SessionShutdownReason>,
	) -> impl Future<Output = Result<Self::Launched, SessionFailure>> + Send;

	/// For a session whose player is to choose the profile: where its application starts then.
	/// [`Self::launch`] started none.
	fn place(launched: &Self::Launched) -> Option<Self::Place>;

	/// Start the application of `context` in such a session. Cancellation is as for [`Self::launch`].
	fn launch_application(
		&self,
		place: &Self::Place,
		context: &SessionContext,
		launch_stop: ShutdownManager<SessionShutdownReason>,
	) -> impl Future<Output = Result<Self::Application, SessionFailure>> + Send;

	fn start(
		&self,
		session: Self::Launched,
		request: StartRequest,
	) -> impl Future<Output = Result<(Self::Active, Vec<StartLatch>), StreamError>> + Send;

	/// Barrier for a reconnect: stop delivering the current epoch of both media. The future
	/// must not borrow the session so the manager can await it unlocked.
	fn pause(&self, session: &Self::Active) -> impl Future<Output = Result<(), StreamError>> + Send + 'static;

	fn resume(
		&self,
		session: &mut Self::Active,
		plan: ResumePlan,
	) -> impl Future<Output = Result<(), StreamError>> + Send;

	/// Change the mode without interrupting the client. False if it cannot be
	/// encoded; the stream then goes on as before.
	fn change_mode(
		&self,
		session: &mut Self::Active,
		plan: ModePlan,
	) -> impl Future<Output = Result<bool, StreamError>> + Send;

	/// Stop the application and complete host cleanup. Must be idempotent; `Ok` for an
	/// absent owner. `Err` keeps the session from being reported idle.
	fn stop_application(&self, unit_name: &str) -> impl Future<Output = Result<(), StopError>> + Send;

	/// The probe of the actual desktop GPU, retained across client generations.
	fn desktop_codec_mask(_launched: &Self::Launched) -> Option<u32> {
		None
	}

	/// The authoritative GPU name and backend table for Desktop Mode.
	fn desktop_video(_launched: &Self::Launched) -> Option<crate::session::capture::portal::DesktopVideoCapabilities> {
		None
	}

	fn desktop_lease(_launched: &Self::Launched) -> Option<String> {
		None
	}
	/// Wait until the desktop guard restored the displays and the sound.
	fn desktop_restored(&self) -> impl Future<Output = bool> + Send {
		async { true }
	}

	/// What the launched session captures, for status reporting.
	fn capture_details(_launched: &Self::Launched) -> Option<crate::session::capture::CaptureDetails> {
		None
	}
}
