//! The optional download of NVIDIA's TrueHDR runtime, which Pyroshine does not
//! contain.
//!
//! The administrator starts it in the web interface, after they accepted
//! NVIDIA's terms there; nothing else does. What is fetched, where it goes and
//! how it is checked is in [`crate::true_hdr_runtime`]. One download runs at a
//! time. Its state is published as [`EventKind::TrueHdr`] when it changes and
//! [`PROGRESS`] apart while it receives data.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use moonshine_management::ManagementError;
use moonshine_management::dto::{LicenseTerms, TrueHdrState, TrueHdrStatus};
use tokio::sync::watch;

use super::hub::{EventKind, Hub};
use super::observers::json;
use crate::https::Client;
use crate::true_hdr_runtime::{self as runtime, Runtime, RuntimeError, State};

const PROGRESS: Duration = Duration::from_millis(500);
/// Longest wait for the server, and for each piece of the download.
const STALL: Duration = Duration::from_secs(30);

type MakeClient = Box<dyn Fn() -> Result<Client, String> + Send + Sync>;
type CheckGpu = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

pub(crate) struct TrueHdr {
	runtime: Option<Arc<Runtime>>,
	/// Why the stream's GPU cannot use the runtime.
	check_gpu: CheckGpu,
	/// The administrator configured a library of their own.
	has_custom_library: bool,
	client: MakeClient,
	stall: Duration,
	activity: Mutex<Activity>,
	hub: Arc<Hub>,
}

enum Activity {
	None,
	Running {
		unpacking: bool,
		received: u64,
		/// Becomes true to stop it.
		cancel: watch::Sender<bool>,
	},
	Failed(String),
}

impl TrueHdr {
	/// For the GPU that the configuration selects.
	pub(super) fn new(gpu: Option<String>, hub: Arc<Hub>) -> Self {
		Self {
			runtime: runtime::shared(),
			check_gpu: Box::new(move || check_gpu(&gpu)),
			has_custom_library: runtime::administrator_library().is_some(),
			client: Box::new(Client::system),
			stall: STALL,
			activity: Mutex::new(Activity::None),
			hub,
		}
	}

	/// With another file than NVIDIA's.
	#[cfg(test)]
	pub(crate) fn for_test(
		runtime: Arc<Runtime>,
		gpu: Result<(), String>,
		client: impl Fn() -> Result<Client, String> + Send + Sync + 'static,
		hub: Arc<Hub>,
	) -> Self {
		Self {
			runtime: Some(runtime),
			check_gpu: Box::new(move || gpu.clone()),
			has_custom_library: false,
			client: Box::new(client),
			stall: Duration::from_secs(5),
			activity: Mutex::new(Activity::None),
			hub,
		}
	}

	/// Delete what an interrupted download left. Call it before the first [`Self::start`].
	pub(super) fn clean(&self) {
		if let Some(runtime) = &self.runtime {
			runtime.clean();
		}
	}

	pub(crate) fn status(&self) -> TrueHdrStatus {
		let Some(runtime) = &self.runtime else {
			return TrueHdrStatus {
				state: TrueHdrState::Unavailable,
				reason: Some("The server's account has no home folder.".into()),
				version: String::new(),
				download_bytes: 0,
				installed_bytes: 0,
				received_bytes: 0,
				in_use: false,
				custom_library: self.has_custom_library,
				source: String::new(),
				terms: Vec::new(),
			};
		};
		let (state, reason, received) = match &*self.activity.lock().unwrap() {
			Activity::Running {
				unpacking, received, ..
			} => {
				let state = if *unpacking {
					TrueHdrState::Unpacking
				} else {
					TrueHdrState::Downloading
				};
				(Some(state), None, *received)
			},
			Activity::Failed(reason) => (Some(TrueHdrState::Failed), Some(reason.clone()), 0),
			Activity::None => (None, None, 0),
		};
		let (state, reason) = match (state, runtime.state()) {
			(Some(state @ (TrueHdrState::Downloading | TrueHdrState::Unpacking)), _) => (state, None),
			(_, State::Complete) => (TrueHdrState::Installed, (self.check_gpu)().err()),
			(Some(state), _) => (state, reason),
			(None, found) => match ((self.check_gpu)(), found) {
				(Err(reason), _) => (TrueHdrState::Unavailable, Some(reason)),
				(Ok(()), State::Damaged(reason)) => (
					TrueHdrState::Failed,
					Some(format!(
						"The installed files are damaged, so they are not used: {reason}."
					)),
				),
				(Ok(()), _) => (TrueHdrState::NotInstalled, None),
			},
		};
		TrueHdrStatus {
			state,
			reason,
			version: runtime.pin.version.clone(),
			download_bytes: runtime.pin.size,
			installed_bytes: runtime.pin.installed_size(),
			received_bytes: received,
			in_use: runtime.is_loaded(),
			custom_library: self.has_custom_library,
			source: runtime.pin.url.host_str().unwrap_or_default().into(),
			terms: runtime::TERMS
				.iter()
				.map(|&(title, url)| LicenseTerms {
					title: title.into(),
					url: url.into(),
				})
				.collect(),
		}
	}

	fn publish(&self) -> TrueHdrStatus {
		let status = self.status();
		self.hub.publish(EventKind::TrueHdr, json(&status));
		status
	}

	/// Begin to download and install the runtime. `terms_accepted`: the administrator accepted
	/// NVIDIA's terms for this download.
	pub(crate) fn start(self: &Arc<Self>, terms_accepted: bool, actor: &str) -> Result<TrueHdrStatus, ManagementError> {
		if !terms_accepted {
			return Err(ManagementError::Invalid(
				"Accept NVIDIA's license terms to download the TrueHDR runtime.".into(),
			));
		}
		let Some(runtime) = self.runtime.clone() else {
			return Err(ManagementError::Conflict(
				"The server's account has no home folder.".into(),
			));
		};
		if self.has_custom_library {
			return Err(ManagementError::Conflict(
				"MOONSHINE_TRUEHDR_LIBRARY names another TrueHDR library, which Pyroshine uses instead of a download."
					.into(),
			));
		}
		(self.check_gpu)().map_err(ManagementError::Conflict)?;
		if runtime.is_loaded() {
			return Err(ManagementError::Conflict(RuntimeError::InUse.to_string()));
		}
		let (cancel, cancelled) = watch::channel(false);
		{
			let mut activity = self.activity.lock().unwrap();
			if matches!(*activity, Activity::Running { .. }) {
				return Err(ManagementError::Conflict("The download is already running.".into()));
			}
			if runtime.state() == State::Complete {
				return Err(ManagementError::Conflict(
					"The TrueHDR runtime is already installed.".into(),
				));
			}
			*activity = Activity::Running {
				unpacking: false,
				received: 0,
				cancel,
			};
		}
		tracing::info!(
			actor,
			version = runtime.pin.version,
			url = %runtime.pin.url,
			"Downloading NVIDIA's TrueHDR runtime at the host operator's request, who accepted its license terms"
		);
		let status = self.publish();
		let this = self.clone();
		tokio::spawn(async move {
			let started = Instant::now();
			let result = this.run(&runtime, cancelled).await;
			let activity = match result {
				Ok(()) => {
					tracing::info!(
						version = runtime.pin.version,
						seconds = started.elapsed().as_secs(),
						"Installed NVIDIA's TrueHDR runtime"
					);
					Activity::None
				},
				Err(RuntimeError::Cancelled) => {
					tracing::info!("The download of NVIDIA's TrueHDR runtime was cancelled");
					Activity::None
				},
				Err(error) => {
					tracing::warn!("NVIDIA's TrueHDR runtime was not installed: {error}");
					Activity::Failed(error.to_string())
				},
			};
			*this.activity.lock().unwrap() = activity;
			this.publish();
		});
		Ok(status)
	}

	async fn run(&self, runtime: &Arc<Runtime>, mut cancelled: watch::Receiver<bool>) -> Result<(), RuntimeError> {
		let begin = {
			let runtime = runtime.clone();
			blocking(move || runtime.begin()).await
		};
		let (attempt, file) = begin?;
		let mut published = Instant::now();
		let client = (self.client)().map_err(RuntimeError::Network);
		let download = async {
			runtime::download(&client?, &runtime.pin, file, self.stall, |bytes| {
				if let Activity::Running { received, .. } = &mut *self.activity.lock().unwrap() {
					*received = bytes;
				}
				if published.elapsed() >= PROGRESS {
					published = Instant::now();
					self.publish();
				}
			})
			.await
		};
		let downloaded = tokio::select! {
			biased;
			_ = cancelled.wait_for(|cancelled| *cancelled) => Err(RuntimeError::Cancelled),
			downloaded = download => downloaded,
		};
		let downloaded = match downloaded {
			Ok(file) => file,
			Err(error) => {
				// Deletes what was downloaded.
				blocking(move || {
					drop(attempt);
					Ok(())
				})
				.await?;
				return Err(error);
			},
		};
		if let Activity::Running { unpacking, .. } = &mut *self.activity.lock().unwrap() {
			*unpacking = true;
		}
		self.publish();
		let runtime = runtime.clone();
		blocking(move || runtime.install(attempt, downloaded, &|| *cancelled.borrow())).await
	}

	/// Stop the download that runs. Without one, forget how the last one failed.
	pub(crate) fn cancel(&self, actor: &str) -> TrueHdrStatus {
		{
			let mut activity = self.activity.lock().unwrap();
			match &*activity {
				Activity::Running { cancel, .. } => {
					tracing::info!(actor, "Cancelling the download of NVIDIA's TrueHDR runtime");
					cancel.send_replace(true);
				},
				_ => *activity = Activity::None,
			}
		}
		self.publish()
	}

	/// Delete the downloaded runtime.
	pub(crate) async fn remove(&self, actor: &str) -> Result<TrueHdrStatus, ManagementError> {
		if matches!(*self.activity.lock().unwrap(), Activity::Running { .. }) {
			return Err(ManagementError::Conflict(
				"The TrueHDR runtime is being downloaded. Cancel that first.".into(),
			));
		}
		let runtime = self.runtime.clone().filter(|runtime| runtime.state() != State::Missing);
		let Some(runtime) = runtime else {
			return Err(ManagementError::NotFound(
				"The TrueHDR runtime is not installed.".into(),
			));
		};
		blocking(move || runtime.remove()).await.map_err(|error| match error {
			RuntimeError::InUse => ManagementError::Conflict(error.to_string()),
			error => ManagementError::Failed(error.to_string()),
		})?;
		tracing::info!(actor, "Removed NVIDIA's TrueHDR runtime");
		Ok(self.publish())
	}
}

async fn blocking<T: Send + 'static>(
	work: impl FnOnce() -> Result<T, RuntimeError> + Send + 'static,
) -> Result<T, RuntimeError> {
	tokio::task::spawn_blocking(work)
		.await
		.unwrap_or_else(|error| match error.try_into_panic() {
			Ok(panic) => std::panic::resume_unwind(panic),
			// The server ends.
			Err(_) => Err(RuntimeError::Cancelled),
		})
}

/// Why the GPU of the streams cannot use the runtime.
fn check_gpu(configured: &Option<String>) -> Result<(), String> {
	if !runtime::is_supported_here() {
		return Err("NVIDIA has its TrueHDR runtime for Linux only for x86-64 processors.".into());
	}
	let node = crate::healthcheck::find_render_node(configured)
		.map_err(|error| format!("The graphics card for streams is unknown: {error}."))?;
	if crate::gpu::vendor_of(&node) != Some(crate::gpu::NVIDIA) {
		return Err("The graphics card that Pyroshine streams with is not from NVIDIA.".into());
	}
	Ok(())
}
