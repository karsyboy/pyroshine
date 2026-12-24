//! Text field notices (control message 0x553B, both directions): a client that asked is told when a
//! text field of an application takes the keyboard focus and when none has it any more, so it can
//! show its own keyboard with the right layout. It types with the normal text input.
//!
//! Native Wayland applications tell the compositor ([`crate::session::compositor::text_input`]);
//! for GTK and Qt applications on X11 the accessibility bus says it
//! ([`crate::session::accessibility`]). Games and Windows applications say nothing. From upstream
//! Moonshine (7f6f0b26, de88c9a5).
//!
//! The request, little-endian: version u8 (not 0), flags u8 (bit 0: send notices), the most text a
//! notice may carry u16. This host sends no text (`TextInputVersion` 1).
//!
//! A notice, little-endian: version u8 (1), kind u8 (0 lower, 1 raise), input type u8, flags u8,
//! serial u32 (one more for each notice), selection start and end u16 (0xFFFF: unknown), text
//! length u16 and reserved u16 (0).

use std::path::PathBuf;

use tokio::sync::watch;

use crate::session::accessibility::FocusWatch;
use crate::session::capture::text_field::{TextField, TextPurpose};

pub(crate) const MESSAGE_TYPE: u16 = 0x553b;
/// `TextInputVersion` in `/serverinfo`, and of each notice.
pub(crate) const VERSION: u8 = 1;
const NOTICE_LENGTH: usize = 16;

/// Bits of a notice's flags.
const SENSITIVE: u8 = 1;
const NO_AUTOCORRECT: u8 = 2;
const NO_AUTOCAPITALIZE: u8 = 4;
const ENTER_SUBMITS: u8 = 8;

/// Whether a request turns the notices on; `None` for one that is not valid.
pub(super) fn decode_request(body: &[u8]) -> Option<bool> {
	match *body {
		[version, flags, low, high, ..] if version != 0 && u16::from_le_bytes([low, high]) <= 4096 => {
			Some(flags & 1 != 0)
		},
		_ => None,
	}
}

/// The text field of the session's applications, and what the client was told of it.
pub(super) struct TextFieldNotices {
	wayland: watch::Receiver<Option<TextField>>,
	/// Runs only while the client wants to know: an application does more work for it.
	x11: Option<FocusWatch>,
	/// The file system of the application's sandbox, where the accessibility bus is.
	sandbox_root: Option<PathBuf>,
	wanted: bool,
	told: Option<TextField>,
	serial: u32,
}

impl TextFieldNotices {
	pub(super) fn new(wayland: watch::Receiver<Option<TextField>>, sandbox_root: Option<PathBuf>) -> Self {
		Self {
			wayland,
			x11: None,
			sandbox_root,
			wanted: false,
			told: None,
			serial: 0,
		}
	}

	/// The client turned the notices on or off, or is gone.
	pub(super) fn follow_client(&mut self, wanted: bool) {
		if self.wanted == wanted {
			return;
		}
		self.wanted = wanted;
		self.told = None;
		self.x11 = self
			.sandbox_root
			.as_ref()
			.filter(|_| wanted)
			.map(|root| FocusWatch::new(root.clone()));
		// A field that has the focus already is news for this client.
		self.wayland.mark_changed();
	}

	/// The next notice. Never ends while the client does not want any.
	pub(super) async fn notice(&mut self) -> [u8; NOTICE_LENGTH] {
		loop {
			if !self.wanted {
				std::future::pending::<()>().await;
			}
			let x11 = async {
				if let Some(x11) = &mut self.x11
					&& x11.field.changed().await.is_ok()
				{
					return;
				}
				std::future::pending().await
			};
			tokio::select! {
				() = x11 => {},
				changed = self.wayland.changed() => if changed.is_err() {
					// The compositor stopped; the session is ending.
					std::future::pending::<()>().await;
				},
			}
			let wayland = *self.wayland.borrow_and_update();
			let x11 = self.x11.as_mut().and_then(|x11| *x11.field.borrow_and_update());
			let field = focused(wayland, x11);
			if self.told != field {
				self.told = field;
				self.serial = self.serial.wrapping_add(1);
				return encode(field, self.serial);
			}
		}
	}
}

/// The compositor knows more about a field than the accessibility bus, but some applications
/// (GTK 3) do not tell it that a field is for a password.
fn focused(wayland: Option<TextField>, x11: Option<TextField>) -> Option<TextField> {
	x11.filter(|field| field.sensitive).or(wayland).or(x11)
}

fn encode(field: Option<TextField>, serial: u32) -> [u8; NOTICE_LENGTH] {
	let mut notice = [0; NOTICE_LENGTH];
	notice[0] = VERSION;
	if let Some(field) = field {
		(notice[1], (notice[2], notice[3])) = (1, describe(field));
	}
	notice[4..8].copy_from_slice(&serial.to_le_bytes());
	// The selection is not known.
	notice[8..12].fill(0xff);
	notice
}

/// The input type and the flags of a field.
fn describe(field: TextField) -> (u8, u8) {
	let input_type = match field.purpose {
		TextPurpose::Digits => 1,
		TextPurpose::Number => 2,
		TextPurpose::Phone => 3,
		TextPurpose::Email => 4,
		TextPurpose::Url => 5,
		TextPurpose::Password => 6,
		TextPurpose::Normal | TextPurpose::Terminal if field.multiline => 8,
		TextPurpose::Normal | TextPurpose::Terminal => 0,
	};
	let prose = !field.sensitive && field.purpose == TextPurpose::Normal;
	let mut flags = 0;
	for (on, flag) in [
		(field.sensitive, SENSITIVE),
		(!prose, NO_AUTOCORRECT),
		(!prose || field.lowercase, NO_AUTOCAPITALIZE),
		(!field.multiline, ENTER_SUBMITS),
	] {
		if on {
			flags |= flag;
		}
	}
	(input_type, flags)
}

#[cfg(test)]
mod tests {
	use super::*;

	const PROSE: TextField = TextField {
		purpose: TextPurpose::Normal,
		multiline: false,
		sensitive: false,
		lowercase: false,
	};
	const PASSWORD: TextField = TextField {
		purpose: TextPurpose::Password,
		sensitive: true,
		..PROSE
	};

	#[test]
	fn requests_turn_notices_on_and_off() {
		assert_eq!(decode_request(&[1, 1, 0, 0]), Some(true));
		// Text and element ids are asked for too.
		assert_eq!(decode_request(&[2, 7, 0, 0x10, 9]), Some(true));
		assert_eq!(decode_request(&[1, 0, 0, 0]), Some(false));
		for bad in [&[0, 1, 0, 0][..], &[1, 1, 1, 0x10], &[1, 1, 0], &[]] {
			assert_eq!(decode_request(bad), None, "{bad:?}");
		}
	}

	#[test]
	fn fields_have_the_keyboard_they_need() {
		let kind = |purpose| describe(TextField { purpose, ..PROSE });
		assert_eq!(describe(PROSE), (0, ENTER_SUBMITS));
		assert_eq!(
			describe(PASSWORD),
			(6, SENSITIVE | NO_AUTOCORRECT | NO_AUTOCAPITALIZE | ENTER_SUBMITS)
		);
		for (purpose, input_type) in [
			(TextPurpose::Digits, 1),
			(TextPurpose::Number, 2),
			(TextPurpose::Phone, 3),
			(TextPurpose::Email, 4),
			(TextPurpose::Url, 5),
			(TextPurpose::Terminal, 0),
		] {
			assert_eq!(
				kind(purpose),
				(input_type, NO_AUTOCORRECT | NO_AUTOCAPITALIZE | ENTER_SUBMITS)
			);
		}
		assert_eq!(
			describe(TextField {
				multiline: true,
				..PROSE
			}),
			(8, 0)
		);
		assert_eq!(
			describe(TextField {
				lowercase: true,
				..PROSE
			})
			.1,
			NO_AUTOCAPITALIZE | ENTER_SUBMITS
		);
	}

	#[test]
	fn a_password_of_an_x11_application_counts() {
		assert_eq!(focused(Some(PROSE), Some(PASSWORD)), Some(PASSWORD));
		assert_eq!(focused(Some(PASSWORD), Some(PROSE)), Some(PASSWORD));
		assert_eq!(focused(None, Some(PROSE)), Some(PROSE));
		assert_eq!(focused(None, None), None);
	}

	#[tokio::test]
	async fn a_client_hears_of_changes_while_it_wants_to() {
		let quiet = async |notices: &mut TextFieldNotices| {
			tokio::time::timeout(std::time::Duration::from_millis(20), notices.notice())
				.await
				.is_err()
		};
		let (field, changes) = watch::channel(Some(PROSE));
		let mut notices = TextFieldNotices::new(changes, None);
		assert!(quiet(&mut notices).await);
		// The field that has the focus already.
		notices.follow_client(true);
		let unknown = [0xff; 4];
		let raised = [&[1, 1, 0, 8, 1, 0, 0, 0][..], &unknown, &[0; 4]].concat();
		assert_eq!(notices.notice().await[..], raised);
		assert!(quiet(&mut notices).await);
		field.send_replace(Some(PROSE));
		assert!(quiet(&mut notices).await, "nothing changed");
		field.send_replace(None);
		let lowered = [&[1, 0, 0, 0, 2, 0, 0, 0][..], &unknown, &[0; 4]].concat();
		assert_eq!(notices.notice().await[..], lowered);
		notices.follow_client(false);
		field.send_replace(Some(PASSWORD));
		assert!(quiet(&mut notices).await);
		// Another client: the serial goes on.
		notices.follow_client(true);
		assert_eq!(notices.notice().await[..8], [1, 1, 6, 15, 3, 0, 0, 0]);
	}
}
