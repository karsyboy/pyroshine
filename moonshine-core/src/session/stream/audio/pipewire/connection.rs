//! A client connection to a PipeWire server, on the calling thread's loop.

use std::cell::RefCell;
use std::os::fd::{AsRawFd, RawFd};
use std::rc::Rc;
use std::time::Duration;

use pipewire as pw;

/// The connection and the loop that runs its callbacks. The thread that made
/// it polls [`Self::fd`] beside its other work.
pub(in crate::session::stream::audio) struct Connection {
	// Dropped in this order: the loop goes last.
	_errors: pw::core::Listener,
	failure: Rc<RefCell<Option<String>>>,
	pub core: pw::core::CoreRc,
	_context: pw::context::ContextRc,
	main_loop: EnteredLoop,
}

/// A loop this thread stays entered in, also between iterations: it marks the
/// thread as the loop's owner, to whom PipeWire's data thread hands a stream's
/// callbacks instead of running them itself.
struct EnteredLoop(pw::main_loop::MainLoopRc);

impl EnteredLoop {
	fn new() -> Result<Self, pw::Error> {
		pw::init();
		let main_loop = pw::main_loop::MainLoopRc::new(None)?;
		// SAFETY: `Drop` leaves the loop once, on the same thread (the type is not `Send`).
		unsafe { main_loop.loop_().enter() };
		Ok(Self(main_loop))
	}
}

impl Drop for EnteredLoop {
	fn drop(&mut self) {
		// SAFETY: entered once by `new`.
		unsafe { self.0.loop_().leave() };
	}
}

impl Connection {
	/// Connect to the server `remote` names (a socket path, or a name that the
	/// PipeWire configuration knows), or to the default one.
	pub fn connect(remote: Option<String>) -> Result<Self, pw::Error> {
		let main_loop = EnteredLoop::new()?;
		let context = pw::context::ContextRc::new(&main_loop.0, None)?;
		let mut properties = pw::properties::properties! { *pw::keys::APP_NAME => "Pyroshine" };
		if let Some(remote) = remote {
			properties.insert(*pw::keys::REMOTE_NAME, remote);
		}
		let core = context.connect_rc(Some(properties))?;
		let failure = Rc::new(RefCell::new(None));
		let errors = core
			.add_listener_local()
			.error({
				let failure = failure.clone();
				move |id, _, _, message| {
					if id == pw::core::PW_ID_CORE {
						failure.borrow_mut().get_or_insert_with(|| message.to_owned());
					} else {
						tracing::debug!(id, message, "PipeWire refused a request");
					}
				}
			})
			.register();
		Ok(Self {
			_errors: errors,
			failure,
			core,
			_context: context,
			main_loop,
		})
	}

	/// Readable when [`Self::dispatch`] has something to do.
	pub fn fd(&self) -> RawFd {
		self.main_loop.0.loop_().fd().as_raw_fd()
	}

	/// Run the callbacks that are due.
	pub fn dispatch(&self) {
		self.main_loop.0.loop_().iterate(pw::loop_::Timeout::None);
	}

	/// Wait for callbacks and run them.
	pub fn wait(&self, timeout: Duration) {
		self.main_loop.0.loop_().iterate(pw::loop_::Timeout::Finite(timeout));
	}

	/// Why the connection ended, once it did.
	pub fn failure(&self) -> Option<String> {
		self.failure.borrow().clone()
	}
}
