//! Clipboard sync (control message `0x5508`, both ways): what the client copies
//! goes on the session's clipboard, and what its applications copy to the client.
//!
//! The frame is Moonlight V+'s and Rubylight's
//! (`rubylight-protocol::clipboard_sync`): version u8, kind u8, token u32, length
//! u32, little-endian, then the data. It has to fit one control message, so larger
//! copies go over HTTPS (`webserver::clipboard`). Compare Moonshine's `nightjar`
//! branch (39079d37).

use std::collections::VecDeque;

use tokio::sync::mpsc;

use super::overlay::Message;
use crate::session::capture::clipboard::{Clipboard, ClipboardItem, ClipboardKind, Copied};

pub(crate) const MESSAGE_TYPE: u16 = 0x5508;
const VERSION: u8 = 1;
const HEADER: usize = 10;
const MAX_FRAME: usize = 65_500;
const TEXT: u8 = 1;
const PNG: u8 = 2;
/// A frame that comes back with one of the last tokens is the host's own.
const REMEMBERED: usize = 32;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Frame {
	kind: u8,
	token: u32,
	data: Vec<u8>,
}

impl Frame {
	pub(super) fn decode(body: &[u8]) -> Option<Self> {
		let (&[version, kind, t0, t1, t2, t3, l0, l1, l2, l3], data) = body.split_first_chunk::<HEADER>()?;
		if version != VERSION || body.len() > MAX_FRAME {
			return None;
		}
		let length = usize::try_from(u32::from_le_bytes([l0, l1, l2, l3])).ok()?;
		Some(Self {
			kind,
			token: u32::from_le_bytes([t0, t1, t2, t3]),
			data: data.get(..length)?.to_vec(),
		})
	}

	fn encode(&self) -> Vec<u8> {
		let mut body = vec![VERSION, self.kind];
		body.extend(self.token.to_le_bytes());
		body.extend((self.data.len() as u32).to_le_bytes());
		body.extend(&self.data);
		body
	}
}

/// Clipboard sync with the client of one stream.
pub(super) struct ClipboardSync {
	clipboard: Clipboard,
	/// The client sends a first frame, an empty text, once it wants the
	/// applications' copies.
	wanted: bool,
	sent: VecDeque<u32>,
	/// Copies on their way from the applications. Replaced with each client.
	read: (mpsc::Sender<ClipboardItem>, mpsc::Receiver<ClipboardItem>),
}

pub(super) enum ClipboardEvent {
	Copied(Copied),
	Read(ClipboardItem),
}

impl ClipboardSync {
	pub(super) fn new(clipboard: Clipboard) -> Self {
		Self {
			clipboard,
			wanted: false,
			sent: VecDeque::new(),
			read: mpsc::channel(4),
		}
	}

	/// Another client may come: it has to ask for the copies itself.
	pub(super) fn forget_client(&mut self) {
		self.wanted = false;
		self.sent.clear();
		self.read = mpsc::channel(4);
	}

	pub(super) fn wanted(&self) -> bool {
		self.wanted
	}

	/// The next thing to follow for a client that [wants](Self::wanted) copies.
	pub(super) async fn event(&mut self) -> ClipboardEvent {
		tokio::select! {
			Ok(()) = self.clipboard.copied.changed() => {
				ClipboardEvent::Copied(*self.clipboard.copied.borrow_and_update())
			},
			Some(item) = self.read.1.recv() => ClipboardEvent::Read(item),
			else => std::future::pending().await,
		}
	}

	/// The client copied something. `allowed`: it may use the clipboard.
	pub(super) fn follow_client(&mut self, frame: Frame, allowed: bool) {
		if !allowed {
			tracing::debug!("Ignoring a copy of a client that may not use the clipboard");
			return;
		}
		if !std::mem::replace(&mut self.wanted, true) {
			// What was copied before it asked is not news.
			self.clipboard.copied.mark_unchanged();
		}
		if self.sent.contains(&frame.token) {
			return;
		}
		let kind = match frame.kind {
			TEXT => ClipboardKind::Text,
			PNG => ClipboardKind::Png,
			_ => return,
		};
		if let Some(item) = ClipboardItem::new(kind, frame.data) {
			self.clipboard.set(item);
		}
	}

	/// An application copied: get it, to send it once it is here.
	pub(super) fn fetch(&self, copied: Copied) {
		let kind = match copied {
			Copied { text: true, .. } => ClipboardKind::Text,
			Copied { image: true, .. } => ClipboardKind::Png,
			_ => return,
		};
		let (clipboard, read) = (self.clipboard.clone(), self.read.0.clone());
		tokio::spawn(async move {
			if let Some(item) = clipboard.read(kind).await {
				let _ = read.send(item).await;
			}
		});
	}

	/// The message with an application's copy; `None` if it does not fit.
	pub(super) fn message(&mut self, item: &ClipboardItem) -> Option<Message> {
		if HEADER + item.bytes().len() > MAX_FRAME {
			tracing::debug!(?item, "This copy is too large for clipboard sync");
			return None;
		}
		let mut token = [0; 4];
		aws_lc_rs::rand::fill(&mut token).ok()?;
		let token = u32::from_le_bytes(token);
		if self.sent.len() == REMEMBERED {
			self.sent.pop_front();
		}
		self.sent.push_back(token);
		let kind = match item.kind() {
			ClipboardKind::Text => TEXT,
			ClipboardKind::Png => PNG,
		};
		let frame = Frame {
			kind,
			token,
			data: item.bytes().to_vec(),
		};
		Some(Message {
			message_type: MESSAGE_TYPE,
			body: frame.encode(),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::capture::clipboard::ClipboardRequest;

	fn sync() -> (
		ClipboardSync,
		calloop::channel::Channel<ClipboardRequest>,
		tokio::sync::watch::Sender<Copied>,
	) {
		let (requests, served) = calloop::channel::channel();
		let (copied_tx, copied) = tokio::sync::watch::channel(Copied::default());
		(ClipboardSync::new(Clipboard { requests, copied }), served, copied_tx)
	}

	fn text(token: u32, text: &str) -> Frame {
		Frame {
			kind: TEXT,
			token,
			data: text.into(),
		}
	}

	#[test]
	fn frames_are_nightjars() {
		// From the test of its `clipboard_sync`.
		let wire = [1, 1, 0x78, 0x56, 0x34, 0x12, 2, 0, 0, 0, b'h', b'i'];
		assert_eq!(text(0x1234_5678, "hi").encode(), wire);
		assert_eq!(Frame::decode(&wire), Some(text(0x1234_5678, "hi")));
		assert_eq!(Frame::decode(&wire[..11]), None, "shorter than it says");
		assert_eq!(Frame::decode(&wire[..5]), None);
		assert_eq!(Frame::decode(&[&[2], &wire[1..]].concat()), None);
	}

	#[test]
	fn a_permitted_clients_copy_is_set_and_the_hosts_own_is_not() {
		let (mut sync, served, _copied) = sync();
		let taken = || match served.try_recv() {
			Ok(ClipboardRequest::Set(item)) => Some(ClipboardItem::clone(&item)),
			_ => None,
		};
		sync.follow_client(text(1, "secret"), false);
		assert!(taken().is_none() && !sync.wanted());
		sync.follow_client(text(2, ""), true);
		assert!(taken().is_none() && sync.wanted(), "its hello");
		sync.follow_client(text(3, "hi"), true);
		assert_eq!(taken(), Some(ClipboardItem::Text("hi".into())));

		let sent = sync.message(&ClipboardItem::Text("from a game".into())).unwrap();
		let back = Frame::decode(&sent.body).unwrap();
		assert_eq!(back.data, b"from a game");
		sync.follow_client(back, true);
		assert!(taken().is_none());
		assert!(sync.message(&ClipboardItem::Text("a".repeat(MAX_FRAME))).is_none());
		sync.forget_client();
		assert!(!sync.wanted());
	}

	#[tokio::test]
	async fn only_copies_after_the_hello_are_followed() {
		let (mut sync, _served, copied) = sync();
		copied.send_modify(|copied| copied.serial = 1);
		sync.follow_client(text(1, ""), true);
		let soon = std::time::Duration::from_millis(20);
		assert!(tokio::time::timeout(soon, sync.event()).await.is_err());
		copied.send_modify(|copied| copied.serial = 2);
		assert!(matches!(
			sync.event().await,
			ClipboardEvent::Copied(Copied { serial: 2, .. })
		));
	}
}
