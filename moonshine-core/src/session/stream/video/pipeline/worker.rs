//! The packet-consumer thread and its message channel.

use tokio::sync::mpsc;

/// Send from a synchronous thread. Credits bound the queued frames below the
/// channel's capacity, so the non-blocking path is the steady state.
pub(super) fn send_blocking<T>(tx: &mpsc::Sender<T>, msg: T) -> Result<(), mpsc::error::SendError<T>> {
	match tx.try_send(msg) {
		Ok(()) => Ok(()),
		Err(mpsc::error::TrySendError::Full(msg)) => tx.blocking_send(msg),
		Err(mpsc::error::TrySendError::Closed(msg)) => Err(mpsc::error::SendError(msg)),
	}
}

/// The packet-consumer thread of one encoder epoch: packetization and FEC
/// without occupying a Tokio worker.
///
/// Normal exits join it so the final packets are delivered and a terminal
/// failure it stopped on is surfaced. Any other exit (an early terminal error)
/// signals cancellation and still joins, so the thread never outlives the
/// pipeline thread's completion guard.
pub(super) struct ConsumerThread {
	cancel: Option<tokio::sync::oneshot::Sender<()>>,
	handle: Option<std::thread::JoinHandle<Result<(), String>>>,
}

impl ConsumerThread {
	pub(super) fn spawn<F>(runtime: &tokio::runtime::Handle, name: &str, future: F) -> Result<Self, String>
	where
		F: std::future::Future<Output = Result<(), String>> + Send + 'static,
	{
		let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
		let runtime = runtime.clone();
		let handle = std::thread::Builder::new()
			.name(name.to_string())
			.spawn(move || {
				crate::session::scheduling::wake_early();
				runtime.block_on(async move {
					tokio::select! {
						biased;
						_ = cancel_rx => Ok(()),
						result = future => result,
					}
				})
			})
			.map_err(|e| format!("failed to start {name} thread: {e}"))?;
		Ok(Self {
			cancel: Some(cancel_tx),
			handle: Some(handle),
		})
	}

	pub(super) fn join(mut self) -> Result<(), String> {
		let handle = self.handle.take().expect("consumer joined once");
		// Keep `self.cancel` alive until after `join` so the consumer drains
		// all queued messages until its sender closes.
		let result = match handle.join() {
			Ok(result) => result,
			Err(_) => Err("packet consumer thread panicked".to_string()),
		};
		let _ = self.cancel.take();
		result
	}
}

impl Drop for ConsumerThread {
	fn drop(&mut self) {
		if let Some(cancel) = self.cancel.take() {
			let _ = cancel.send(());
		}
		if let Some(handle) = self.handle.take() {
			let _ = handle.join();
		}
	}
}
