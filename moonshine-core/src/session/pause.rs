//! Pausing the application of a session.
//!
//! The session, its streams and the last picture stay; the application and
//! everything it started get no CPU time ([`crate::sandbox::pause`]). A paused
//! application stays paused when its client leaves, runs again for the next
//! stream, and always runs before it is stopped.

use std::time::SystemTime;

use tokio::sync::watch;

use crate::sandbox::{self, FreezeError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Paused {
	pub processes: usize,
	pub since: SystemTime,
}

type Freeze = fn(&str) -> Result<usize, FreezeError>;
type Thaw = fn(&str) -> Result<(), FreezeError>;

pub(crate) struct GamePause {
	/// The sandbox's registry name.
	application: String,
	freeze: Freeze,
	thaw: Thaw,
	state: watch::Sender<Option<Paused>>,
	/// One change at a time.
	turn: tokio::sync::Mutex<()>,
}

impl GamePause {
	pub(crate) fn new(application: &str) -> Self {
		Self::with(application, sandbox::pause, sandbox::resume)
	}

	/// One whose application always does as told.
	#[cfg(test)]
	pub(crate) fn for_test() -> Self {
		Self::with("test", |_| Ok(3), |_| Ok(()))
	}

	fn with(application: &str, freeze: Freeze, thaw: Thaw) -> Self {
		Self {
			application: application.into(),
			freeze,
			thaw,
			state: watch::Sender::new(None),
			turn: Default::default(),
		}
	}

	pub(crate) fn state(&self) -> Option<Paused> {
		*self.state.borrow()
	}

	pub(crate) fn subscribe(&self) -> watch::Receiver<Option<Paused>> {
		self.state.subscribe()
	}

	/// Pause the application; one that is paused already stays so.
	pub(crate) async fn pause(&self) -> Result<Paused, FreezeError> {
		let _turn = self.turn.lock().await;
		if let Some(paused) = self.state() {
			return Ok(paused);
		}
		let (application, freeze) = (self.application.clone(), self.freeze);
		let processes = blocking(move || freeze(&application)).await?;
		tracing::info!(processes, "The application is paused");
		let paused = Paused {
			processes,
			since: SystemTime::now(),
		};
		self.state.send_replace(Some(paused));
		Ok(paused)
	}

	/// Let the application run; one that runs already does so.
	pub(crate) async fn resume(&self) -> Result<(), FreezeError> {
		let _turn = self.turn.lock().await;
		if self.state().is_none() {
			return Ok(());
		}
		let (application, thaw) = (self.application.clone(), self.thaw);
		blocking(move || thaw(&application)).await?;
		tracing::info!("The application runs again");
		self.state.send_replace(None);
		Ok(())
	}
}

async fn blocking<T: Send + 'static>(
	work: impl FnOnce() -> Result<T, FreezeError> + Send + 'static,
) -> Result<T, FreezeError> {
	tokio::task::spawn_blocking(work)
		.await
		.map_err(|error| FreezeError::Io(std::io::Error::other(error)))?
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::Arc;
	use std::time::Duration;

	/// A client asks for a pause and leaves; the next stream starts before the
	/// pause is complete.
	#[tokio::test]
	async fn a_resume_ends_a_pause_that_is_still_under_way() {
		let slow: Freeze = |_| {
			std::thread::sleep(Duration::from_millis(200));
			Ok(1)
		};
		let game = Arc::new(GamePause::with("test", slow, |_| Ok(())));
		let pause = tokio::spawn({
			let game = game.clone();
			async move { game.pause().await }
		});
		tokio::time::sleep(Duration::from_millis(50)).await;
		assert_eq!(game.state(), None, "not paused yet");
		game.resume().await.unwrap();
		assert_eq!(pause.await.unwrap().unwrap().processes, 1);
		assert_eq!(game.state(), None);
	}
}
