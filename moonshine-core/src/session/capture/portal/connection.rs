//! The capture thread's connection to the desktop's PipeWire.

use std::cell::{Cell, RefCell};
use std::os::fd::BorrowedFd;
use std::rc::Rc;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use pipewire as pw;

use super::capture_loop::FORMAT_TIMEOUT;
use crate::desktop::Target;
use crate::session::manager::SessionShutdownReason;

pub(crate) struct Connection {
	_core_listener: pw::core::Listener,
	error: Rc<RefCell<Option<String>>>,
	pub core: pw::core::CoreRc,
	_context: pw::context::ContextRc,
	pub mainloop: pw::main_loop::MainLoopRc,
}

impl Connection {
	pub fn open() -> Result<Self, String> {
		pw::init();
		let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("Cannot start PipeWire: {e}."))?;
		let context =
			pw::context::ContextRc::new(&mainloop, None).map_err(|e| format!("Cannot start PipeWire: {e}."))?;
		let remote = crate::runtime::desktop_pipewire_remote();
		tracing::debug!(?remote, "Connecting desktop capture to PipeWire");
		let remote = remote.map(|remote| pw::properties::properties! { "remote.name" => remote });
		let core = context
			.connect_rc(remote)
			.map_err(|e| format!("Cannot connect to the desktop's PipeWire: {e}."))?;
		let error: Rc<RefCell<Option<String>>> = Rc::default();
		let slot = error.clone();
		let listener = core
			.add_listener_local()
			.error(move |id, _, result, message| {
				if id == pw::core::PW_ID_CORE {
					slot.borrow_mut()
						.get_or_insert_with(|| format!("PipeWire error {result}: {message}"));
				}
			})
			.register();
		Ok(Self {
			_core_listener: listener,
			error,
			core,
			_context: context,
			mainloop,
		})
	}

	/// Why the connection broke, if it did.
	pub fn error(&self) -> Option<String> {
		self.error.borrow().clone()
	}

	pub fn fd(&self) -> BorrowedFd<'_> {
		self.mainloop.loop_().fd()
	}

	/// Run the callbacks that are due, or wait for one.
	pub fn iterate(&self, timeout: pw::loop_::Timeout) {
		self.mainloop.loop_().iterate(timeout);
	}

	/// Wait until PipeWire handled everything this connection sent.
	pub fn roundtrip(&self, stop: &ShutdownManager<SessionShutdownReason>) -> Result<(), String> {
		let done = Rc::new(Cell::new(false));
		let sequence = self.core.sync(0).map_err(|e| e.to_string())?;
		let received = done.clone();
		let _listener = self
			.core
			.add_listener_local()
			.done(move |id, seq| {
				if id == pw::core::PW_ID_CORE && seq == sequence {
					received.set(true);
				}
			})
			.register();
		let deadline = Instant::now() + FORMAT_TIMEOUT;
		while !done.get() {
			if stop.is_shutdown_triggered() || Instant::now() >= deadline {
				return Err("PipeWire did not acknowledge capture disconnection before replacement".into());
			}
			self.iterate(pw::loop_::Timeout::Finite(Duration::from_millis(5)));
		}
		Ok(())
	}

	/// Resolve the node ID in this connection's registry. `target.object` takes
	/// object.serial (or node.name), not the registry's numeric global ID.
	/// Do not start a stream that the session manager might link to another node.
	pub fn resolve(&self, target: &Target, stop: &ShutdownManager<SessionShutdownReason>) -> Result<Target, String> {
		let registry = self.core.get_registry_rc().map_err(|e| e.to_string())?;
		let found = Rc::new(RefCell::new(None));
		let id = target.node_id;
		let _listener = registry
			.add_listener_local()
			.global({
				let found = found.clone();
				move |global| {
					if global.id == id && global.type_ == pw::types::ObjectType::Node {
						let serial = global
							.props
							.and_then(|props| props.get("object.serial"))
							.and_then(|value| value.parse::<u64>().ok());
						let name = global.props.and_then(|props| props.get("node.name")).map(str::to_owned);
						*found.borrow_mut() = Some((serial, name));
					}
				}
			})
			.global_remove({
				let found = found.clone();
				move |removed| {
					if removed == id {
						*found.borrow_mut() = None;
					}
				}
			})
			.register();
		let deadline = Instant::now() + FORMAT_TIMEOUT;
		loop {
			if stop.is_shutdown_triggered() {
				return Err("Desktop setup was cancelled".into());
			}
			if let Some((Some(serial), name)) = found.borrow().as_ref() {
				if target.serial.is_some_and(|expected| expected != *serial) {
					return Err(format!("PipeWire node {id} changed identity before capture"));
				}
				let mut resolved = target.clone();
				resolved.serial = Some(*serial);
				tracing::debug!(node_id = id, object_serial = *serial, node_name = ?name, "Resolved desktop PipeWire capture target");
				return Ok(resolved);
			}
			if Instant::now() >= deadline {
				return Err(format!(
					"PipeWire node {id} with an object.serial is not visible on the desktop capture connection"
				));
			}
			self.iterate(pw::loop_::Timeout::Finite(Duration::from_millis(10)));
		}
	}
}
