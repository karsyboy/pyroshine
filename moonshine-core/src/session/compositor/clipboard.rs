//! The clipboard of Game Mode's applications: between X11 and Wayland ones, and
//! with the client's (`session::capture::clipboard`).

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::time::Instant;

use rustix::event::{PollFd, PollFlags, poll};
use smithay::wayland::selection::SelectionTarget;
use smithay::wayland::selection::data_device::{
	clear_data_device_selection, request_data_device_client_selection, set_data_device_selection,
};
use smithay::xwayland::X11Surface;
use tokio::sync::{oneshot, watch};

use super::state::MoonshineCompositor;
use crate::session::capture::clipboard::{ClipboardItem, ClipboardKind, ClipboardRequest, Copied, PATIENCE};

/// Who provides what the compositor offers to Wayland applications.
#[derive(Clone)]
pub(crate) enum SelectionProvider {
	X11,
	Client(Arc<ClipboardItem>),
}

/// Whose copy the clipboard holds.
#[derive(Default)]
enum Owner {
	#[default]
	Nobody,
	Wayland(Vec<String>),
	X11(Vec<String>),
	Client(Arc<ClipboardItem>),
}

pub(super) struct SessionClipboard {
	owner: Owner,
	copied: watch::Sender<Copied>,
	transfers: Transfers,
}

impl SessionClipboard {
	pub(super) fn new(copied: watch::Sender<Copied>) -> Self {
		Self {
			owner: Owner::Nobody,
			copied,
			transfers: Transfers::default(),
		}
	}

	fn announce(&self, mime_types: &[String]) {
		tracing::debug!(?mime_types, "An application copied something");
		let has = |kind: ClipboardKind| {
			mime_types
				.iter()
				.any(|mime_type| kind.mime_types().contains(&mime_type.as_str()))
		};
		self.copied.send_modify(|copied| {
			*copied = Copied {
				serial: copied.serial + 1,
				text: has(ClipboardKind::Text),
				image: has(ClipboardKind::Png),
			}
		});
	}
}

impl MoonshineCompositor {
	/// A Wayland application copied, or its copy is gone.
	pub(super) fn wayland_copied(&mut self, mime_types: Option<Vec<String>>) {
		self.offer_to_x11(mime_types.clone());
		self.clipboard.owner = match mime_types {
			Some(mime_types) => {
				self.clipboard.announce(&mime_types);
				Owner::Wayland(mime_types)
			},
			None => Owner::Nobody,
		};
	}

	/// An X11 application copied.
	pub(super) fn x11_copied(&mut self, mime_types: Vec<String>) {
		set_data_device_selection(
			&self.display_handle,
			&self.seat,
			mime_types.clone(),
			SelectionProvider::X11,
		);
		self.clipboard.announce(&mime_types);
		self.clipboard.owner = Owner::X11(mime_types);
	}

	pub(super) fn x11_copy_gone(&mut self) {
		if matches!(self.clipboard.owner, Owner::X11(_)) {
			clear_data_device_selection(&self.display_handle, &self.seat);
			self.clipboard.owner = Owner::Nobody;
		}
	}

	/// A Wayland application pastes what the compositor offers.
	pub(super) fn paste_to_wayland(&mut self, mime_type: String, to: OwnedFd, provider: &SelectionProvider) {
		match provider {
			SelectionProvider::X11 => self.request_x11(mime_type, to),
			SelectionProvider::Client(item) => self.clipboard.transfers.hand_over(item.clone(), to),
		}
	}

	/// An X11 application pastes what an X11 one did not copy.
	pub(super) fn paste_to_x11(&mut self, mime_type: String, to: OwnedFd) {
		match &self.clipboard.owner {
			Owner::Client(item) => self.clipboard.transfers.hand_over(item.clone(), to),
			Owner::Wayland(_) => self.request_wayland(mime_type, to),
			Owner::X11(_) | Owner::Nobody => {},
		}
	}

	pub(super) fn serve_clipboard(&mut self, request: ClipboardRequest) {
		match request {
			ClipboardRequest::Set(item) => {
				tracing::debug!(?item, "The client's copy is on the clipboard");
				let mime_types: Vec<String> = item.kind().mime_types().iter().map(|name| name.to_string()).collect();
				set_data_device_selection(
					&self.display_handle,
					&self.seat,
					mime_types.clone(),
					SelectionProvider::Client(item.clone()),
				);
				self.offer_to_x11(Some(mime_types));
				self.clipboard.owner = Owner::Client(item);
			},
			ClipboardRequest::Read(kind, reply) => self.read_clipboard(kind, reply),
		}
	}

	fn read_clipboard(&mut self, kind: ClipboardKind, reply: oneshot::Sender<ClipboardItem>) {
		let offered = match &self.clipboard.owner {
			Owner::Client(item) => {
				if item.kind() == kind {
					let _ = reply.send(ClipboardItem::clone(item));
				}
				return;
			},
			Owner::Wayland(offered) | Owner::X11(offered) => offered,
			Owner::Nobody => return,
		};
		let Some(mime_type) = kind
			.mime_types()
			.iter()
			.find(|name| offered.iter().any(|offered| offered == *name))
		else {
			return;
		};
		let Ok((from, to)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else {
			return;
		};
		if matches!(self.clipboard.owner, Owner::X11(_)) {
			self.request_x11(mime_type.to_string(), to);
		} else {
			self.request_wayland(mime_type.to_string(), to);
		}
		self.clipboard.transfers.read(move || {
			if let Some(item) = receive(from, kind.limit()).and_then(|data| ClipboardItem::new(kind, data)) {
				let _ = reply.send(item);
			}
		});
	}

	fn offer_to_x11(&mut self, mime_types: Option<Vec<String>>) {
		let Some(wm) = &mut self.x11.wm else {
			return;
		};
		if let Err(error) = wm.new_selection(SelectionTarget::Clipboard, mime_types) {
			tracing::debug!(%error, "Cannot offer the clipboard to X11 applications");
		}
		// Smithay leaves that request in its buffer. Restacking no windows does
		// nothing but flush it, and waits for no answer.
		let _ = wm.update_stacking_order_upwards(std::iter::empty::<&X11Surface>());
	}

	fn request_x11(&mut self, mime_type: String, to: OwnedFd) {
		if let Some(wm) = &mut self.x11.wm
			&& let Err(error) = wm.send_selection(SelectionTarget::Clipboard, mime_type, to)
		{
			tracing::debug!(%error, "Cannot ask an X11 application for its copy");
		}
	}

	fn request_wayland(&self, mime_type: String, to: OwnedFd) {
		if let Err(error) = request_data_device_client_selection::<Self>(&self.seat, mime_type, to) {
			tracing::debug!(%error, "Cannot ask a Wayland application for its copy");
		}
	}
}

/// The most transfers in each direction at once. Each has a thread for up to [`PATIENCE`], and an application can ask for any number.
const MAX_TRANSFERS: usize = 16;

/// The transfers under way. Applications may take their time, so none runs on the compositor's thread.
#[derive(Default)]
struct Transfers {
	/// Pastes of the client's copy, which any application can ask for.
	pastes: Arc<()>,
	/// The client reading what an application copied. Pastes cannot take these places.
	reads: Arc<()>,
}

impl Transfers {
	/// With too many under way `work` is dropped, and with it its end of the pipe: whoever pastes gets nothing.
	fn start(places: &Arc<()>, name: &str, work: impl FnOnce() + Send + 'static) {
		if Arc::strong_count(places) > MAX_TRANSFERS {
			tracing::debug!("Too many clipboard transfers at once");
			return;
		}
		let running = places.clone();
		let work = move || {
			let _running = running;
			work();
		};
		if let Err(error) = std::thread::Builder::new().name(name.into()).spawn(work) {
			tracing::debug!(%error, "Cannot transfer the clipboard");
		}
	}

	fn hand_over(&self, item: Arc<ClipboardItem>, to: OwnedFd) {
		Self::start(&self.pastes, "clipboard-write", move || send(item.bytes(), to));
	}

	fn read(&self, work: impl FnOnce() + Send + 'static) {
		Self::start(&self.reads, "clipboard-read", work);
	}
}

/// Wait until `fd` is ready; false once `deadline` is over.
fn ready(fd: &impl AsFd, flags: PollFlags, deadline: Instant) -> bool {
	let left = deadline.saturating_duration_since(Instant::now());
	let Ok(left) = left.try_into() else {
		return false;
	};
	matches!(poll(&mut [PollFd::new(fd, flags)], Some(&left)), Ok(ready) if ready > 0)
}

fn receive(from: OwnedFd, limit: usize) -> Option<Vec<u8>> {
	rustix::io::ioctl_fionbio(&from, true).ok()?;
	let mut from = std::fs::File::from(from);
	let deadline = Instant::now() + PATIENCE;
	let mut data = Vec::new();
	let mut part = [0; 64 * 1024];
	while ready(&from, PollFlags::IN, deadline) {
		match from.read(&mut part) {
			Ok(0) => return Some(data),
			Ok(read) if data.len() + read <= limit => data.extend_from_slice(&part[..read]),
			Err(error) if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {},
			Ok(_) | Err(_) => return None,
		}
	}
	None
}

fn send(mut data: &[u8], to: OwnedFd) {
	if rustix::io::ioctl_fionbio(&to, true).is_err() {
		return;
	}
	let mut to = std::fs::File::from(to);
	let deadline = Instant::now() + PATIENCE;
	while !data.is_empty() && ready(&to, PollFlags::OUT, deadline) {
		match to.write(data) {
			Ok(written) => data = &data[written..],
			Err(error) if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {},
			// The application changed its mind.
			Err(_) => return,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn copies_larger_than_a_pipe_arrive_whole() {
		let (from, to) = rustix::pipe::pipe().unwrap();
		let copy: Vec<u8> = (0..300_000_u32).map(|value| value as u8).collect();
		let sent = copy.clone();
		let sender = std::thread::spawn(move || send(&sent, to));
		assert_eq!(receive(from, copy.len()), Some(copy));
		sender.join().unwrap();
	}

	#[test]
	fn too_much_is_not_taken_and_a_reader_that_left_is_no_failure() {
		let (from, to) = rustix::pipe::pipe().unwrap();
		let sender = std::thread::spawn(move || send(&[1; 100_000], to));
		assert_eq!(receive(from, 99_999), None);
		sender.join().unwrap();
	}

	#[test]
	fn an_application_that_pastes_without_end_gets_a_few_threads() {
		let transfers = Transfers::default();
		let (release, released) = std::sync::mpsc::channel::<()>();
		let released = Arc::new(std::sync::Mutex::new(released));
		let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let ask = || {
			let (released, started) = (released.clone(), started.clone());
			Transfers::start(&transfers.pastes, "clipboard-write", move || {
				started.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				let _ = released.lock().unwrap().recv();
			});
		};
		(0..1000).for_each(|_| ask());
		assert_eq!(Arc::strong_count(&transfers.pastes) - 1, MAX_TRANSFERS);
		// The client can still read what an application copied.
		let (read, was_read) = std::sync::mpsc::channel();
		transfers.read(move || read.send(()).unwrap());
		was_read.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
		// Those that are over make room.
		drop(release);
		let deadline = Instant::now() + std::time::Duration::from_secs(5);
		while Arc::strong_count(&transfers.pastes) > 1 {
			assert!(Instant::now() < deadline, "the transfers end");
			std::thread::yield_now();
		}
		assert_eq!(started.load(std::sync::atomic::Ordering::Relaxed), MAX_TRANSFERS);
		ask();
		while Arc::strong_count(&transfers.pastes) > 1 {
			assert!(Instant::now() < deadline, "another transfer runs");
			std::thread::yield_now();
		}
		assert_eq!(started.load(std::sync::atomic::Ordering::Relaxed), MAX_TRANSFERS + 1);
	}

	#[test]
	fn copies_are_announced_with_what_they_offer() {
		let (tx, rx) = watch::channel(Copied::default());
		let clipboard = SessionClipboard::new(tx);
		clipboard.announce(&["UTF8_STRING".into(), "text/html".into()]);
		assert_eq!(
			*rx.borrow(),
			Copied {
				serial: 1,
				text: true,
				image: false
			}
		);
		clipboard.announce(&["image/png".into()]);
		assert_eq!(
			(rx.borrow().serial, rx.borrow().text, rx.borrow().image),
			(2, false, true)
		);
	}
}
