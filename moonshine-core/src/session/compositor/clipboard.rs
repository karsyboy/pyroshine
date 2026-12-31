//! The clipboard of Game Mode's applications: between X11 and Wayland ones, and
//! with the client's (`session::capture::clipboard`).

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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
	/// What waits for an X11 application to hand over its copy.
	asked: Lent,
}

impl SessionClipboard {
	pub(super) fn new(copied: watch::Sender<Copied>) -> Self {
		Self {
			owner: Owner::Nobody,
			copied,
			transfers: Transfers::default(),
			asked: Lent::default(),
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
			Owner::Client(item) => {
				if self.clipboard.transfers.passed_on.add(item.bytes().len()) {
					self.clipboard.transfers.hand_over(item.clone(), to);
				}
			},
			Owner::Wayland(_) => {
				// The application that copied may never close its end, and the window manager reads from `to` until then.
				let Ok((from, end)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else {
					return;
				};
				if self.clipboard.transfers.pass_on(from, to) {
					self.request_wayland(mime_type, end);
				}
			},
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
		// The window manager keeps it until the application answers, for good if it never does.
		if !self.clipboard.asked.lend(&to) {
			tracing::debug!("Too many requests wait for X11 applications to hand over what they copied");
			return;
		}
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

/// The most that an X11 application gets of what a Wayland one copied.
const MAX_PASTE: usize = 64 * 1024 * 1024;

/// The most that all of them get in a session. The window manager keeps what an application does not take, for each of its
/// windows, and does not say so.
const MAX_PASSED_ON: usize = 2 * 1024 * 1024 * 1024;

/// The transfers under way. Applications may take their time, so none runs on the compositor's thread.
#[derive(Default)]
struct Transfers {
	/// Pastes of the client's copy, which any application can ask for.
	pastes: Arc<()>,
	/// The client reading what an application copied. Pastes cannot take these places.
	reads: Arc<()>,
	passed_on: Arc<PassedOn>,
}

/// Bytes given to the window manager for X11 applications in this session.
#[derive(Default)]
struct PassedOn(AtomicUsize);

impl PassedOn {
	/// Count `more`; false if that is too much, and they must not be given.
	fn add(&self, more: usize) -> bool {
		let allowed = self.0.fetch_add(more, Ordering::Relaxed) + more <= MAX_PASSED_ON;
		if !allowed {
			tracing::warn!("X11 applications of this session pasted too much; they get nothing more");
		}
		allowed
	}
}

/// Descriptors that were given away inside the process, to somebody who does not say when they are closed.
#[derive(Default)]
struct Lent(Vec<(RawFd, (u64, u64))>);

impl Lent {
	/// Note `fd`, which is given away next. False if [`MAX_TRANSFERS`] are still open.
	fn lend(&mut self, fd: &OwnedFd) -> bool {
		// Another descriptor may have the number by now, but hardly of the same file.
		let file = |fd: BorrowedFd| rustix::fs::fstat(fd).ok().map(|of| (of.st_dev, of.st_ino));
		self.0.retain(|(number, of)| {
			// SAFETY: only asked what it is; a number that is not open is an error.
			let number = unsafe { BorrowedFd::borrow_raw(*number) };
			file(number) == Some(*of)
		});
		let Some(of) = file(fd.as_fd()).filter(|_| self.0.len() < MAX_TRANSFERS) else {
			return false;
		};
		self.0.retain(|(number, _)| *number != fd.as_raw_fd());
		self.0.push((fd.as_raw_fd(), of));
		true
	}
}

impl Transfers {
	/// With too many under way `work` is dropped, and with it its end of the pipe: whoever pastes gets nothing.
	/// False: it does not run.
	fn start(places: &Arc<()>, name: &str, work: impl FnOnce() + Send + 'static) -> bool {
		if Arc::strong_count(places) > MAX_TRANSFERS {
			tracing::debug!("Too many clipboard transfers at once");
			return false;
		}
		let running = places.clone();
		let work = move || {
			let _running = running;
			work();
		};
		std::thread::Builder::new()
			.name(name.into())
			.spawn(work)
			.inspect_err(|error| tracing::debug!(%error, "Cannot transfer the clipboard"))
			.is_ok()
	}

	/// What a Wayland application copied, to the window manager, which hands it to the X11 application that pastes.
	fn pass_on(&self, from: OwnedFd, to: OwnedFd) -> bool {
		let passed_on = self.passed_on.clone();
		Self::start(&self.pastes, "clipboard-pass", move || {
			if let Some(data) = receive(from, MAX_PASTE)
				&& passed_on.add(data.len())
			{
				send(&data, to);
			}
		})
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
	fn what_was_given_away_counts_until_it_is_closed() {
		let mut lent = Lent::default();
		let pipe = || rustix::pipe::pipe().unwrap();
		let mut kept: Vec<_> = (0..MAX_TRANSFERS).map(|_| pipe()).collect();
		assert!(kept.iter().all(|(_, to)| lent.lend(to)));
		let more = pipe();
		assert!(!lent.lend(&more.1));
		// A file that gets the number of one that was closed is not that one.
		drop(kept.pop());
		let _others = [(); 8].map(|()| std::fs::File::open("/dev/null").unwrap());
		assert!(lent.lend(&more.1));
		assert!(!lent.lend(&pipe().1));
		// One that is given away again counts once.
		drop(kept);
		assert!((0..100).all(|_| lent.lend(&more.1)));
	}

	#[test]
	fn a_wayland_copy_reaches_x11_whole_or_not_at_all() {
		let transfers = Transfers::default();
		let data: Vec<u8> = (0..300_000u32).map(|n| n as u8).collect();
		let paste = |write: Box<dyn FnOnce(std::fs::File) + Send>| {
			let ((from, end), (result, to)) = (rustix::pipe::pipe().unwrap(), rustix::pipe::pipe().unwrap());
			let passed = transfers.pass_on(from, to);
			let writer = std::thread::spawn(move || write(end.into()));
			let mut got = Vec::new();
			std::fs::File::from(result).read_to_end(&mut got).unwrap();
			writer.join().unwrap();
			(passed, got)
		};
		let sent = data.clone();
		assert_eq!(
			paste(Box::new(move |mut to| to.write_all(&sent).unwrap())),
			(true, data)
		);
		let vast = |mut to: std::fs::File| drop(to.write_all(&vec![1; MAX_PASTE + 1]));
		assert_eq!(paste(Box::new(vast)), (true, Vec::new()));
		// An application that never closes its end does not keep the window manager's.
		let (done, wait) = std::sync::mpsc::channel::<()>();
		let ((from, _end), (result, to)) = (rustix::pipe::pipe().unwrap(), rustix::pipe::pipe().unwrap());
		assert!(transfers.pass_on(from, to));
		std::thread::spawn(move || {
			let mut got = Vec::new();
			std::fs::File::from(result).read_to_end(&mut got).unwrap();
			assert!(got.is_empty());
			drop(done);
		});
		assert_eq!(
			wait.recv_timeout(PATIENCE * 2),
			Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
		);
		transfers.passed_on.0.store(MAX_PASSED_ON - 4, Ordering::Relaxed);
		let write = |data: &'static [u8]| paste(Box::new(move |mut to| to.write_all(data).unwrap()));
		assert_eq!(write(b"four"), (true, b"four".to_vec()));
		assert_eq!(write(b"more"), (true, Vec::new()), "that is too much in all");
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
