//! The clipboard of a session's applications, for a client that shares its own.
//!
//! Only Game Mode has one: its applications share the compositor's. Desktop Mode
//! would need the desktop's consent for it, which may ask again.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{oneshot, watch};

/// Text of a copy at most; more is not taken.
pub(crate) const MAX_TEXT: usize = 1024 * 1024;
pub(crate) const MAX_IMAGE: usize = 16 * 1024 * 1024;
/// An application that does not hand its copy over in this time has none.
pub(crate) const PATIENCE: Duration = Duration::from_secs(5);

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClipboardKind {
	Text,
	Png,
}

impl ClipboardKind {
	/// The names applications know it by, the best first.
	pub(crate) fn mime_types(self) -> &'static [&'static str] {
		match self {
			Self::Text => &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"],
			Self::Png => &["image/png"],
		}
	}

	pub(crate) fn limit(self) -> usize {
		match self {
			Self::Text => MAX_TEXT,
			Self::Png => MAX_IMAGE,
		}
	}
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ClipboardItem {
	Text(String),
	Png(Vec<u8>),
}

/// Never the content: it may be a password.
impl std::fmt::Debug for ClipboardItem {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{:?} of {} bytes", self.kind(), self.bytes().len())
	}
}

impl ClipboardItem {
	/// `None` if `data` is empty, too much, or not what `kind` says.
	pub(crate) fn new(kind: ClipboardKind, data: Vec<u8>) -> Option<Self> {
		if data.is_empty() || data.len() > kind.limit() {
			return None;
		}
		match kind {
			ClipboardKind::Text => String::from_utf8(data).ok().map(Self::Text),
			ClipboardKind::Png => data.starts_with(PNG_SIGNATURE).then_some(Self::Png(data)),
		}
	}

	pub(crate) fn kind(&self) -> ClipboardKind {
		match self {
			Self::Text(_) => ClipboardKind::Text,
			Self::Png(_) => ClipboardKind::Png,
		}
	}

	pub(crate) fn bytes(&self) -> &[u8] {
		match self {
			Self::Text(text) => text.as_bytes(),
			Self::Png(image) => image,
		}
	}
}

pub(crate) enum ClipboardRequest {
	Set(Arc<ClipboardItem>),
	Read(ClipboardKind, oneshot::Sender<ClipboardItem>),
}

/// What an application copied last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Copied {
	/// Grows with each copy.
	pub serial: u64,
	pub text: bool,
	pub image: bool,
}

/// The session's end of it.
#[derive(Clone)]
pub(crate) struct Clipboard {
	pub requests: calloop::channel::Sender<ClipboardRequest>,
	/// Copies of the applications, not what was [`set`](Self::set).
	pub copied: watch::Receiver<Copied>,
}

impl Clipboard {
	pub(crate) fn set(&self, item: ClipboardItem) {
		let _ = self.requests.send(ClipboardRequest::Set(Arc::new(item)));
	}

	pub(crate) async fn read(&self, kind: ClipboardKind) -> Option<ClipboardItem> {
		let (reply, item) = oneshot::channel();
		self.requests.send(ClipboardRequest::Read(kind, reply)).ok()?;
		// The compositor drops the reply once the application's time is over.
		tokio::time::timeout(PATIENCE * 2, item).await.ok()?.ok()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_real_text_and_images_are_items() {
		use ClipboardKind::{Png, Text};
		let text = ClipboardItem::new(Text, b"gr\xc3\xbc\xc3\x9fe".to_vec()).unwrap();
		assert_eq!(text, ClipboardItem::Text("grüße".into()));
		assert_eq!(format!("{text:?}"), "Text of 7 bytes", "not in the log");
		assert_eq!(ClipboardItem::new(Text, b"\xff".to_vec()), None);
		assert_eq!(ClipboardItem::new(Text, Vec::new()), None);
		assert_eq!(ClipboardItem::new(Text, vec![b'a'; MAX_TEXT + 1]), None);
		assert_eq!(ClipboardItem::new(Png, b"GIF89a".to_vec()), None);
		assert!(ClipboardItem::new(Png, PNG_SIGNATURE.to_vec()).is_some());
	}
}
