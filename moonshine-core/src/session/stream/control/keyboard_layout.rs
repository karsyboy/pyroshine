//! The layout of the client's keyboard (`0x553E`). A client sends key positions,
//! which the session's keymap turns into characters; with
//! `[compositor.keyboard].layout = "client"` that keymap follows the client's
//! keyboard. Sent when the stream starts and when the layout changes.
//!
//! Layout, little-endian: version u8 (not 0), source u8, tag length u8, reserved
//! u8, Windows layout id u32, then the tag in printable ASCII. Later versions
//! only append. After upstream Moonshine's `keyboard_layout.rs` (37a24abe).

use crate::session::capture::input::KeyboardLayout;

pub(crate) const MESSAGE_TYPE: u16 = 0x553E;
/// `KeyboardLayoutVersion` in `/serverinfo`.
pub(crate) const VERSION: u8 = 1;

/// Longest tag in bytes.
const MAX_TAG: usize = 64;

/// `None` for a malformed message, a layout that is not known here, and a
/// language (source 2). Android sends the language of its on-screen keyboard,
/// which says nothing about the keys: with a German one, its letter Z would
/// become a Y.
pub(super) fn decode(body: &[u8]) -> Option<KeyboardLayout> {
	let [version, source, tag_length, _, a, b, c, d, rest @ ..] = body else {
		return None;
	};
	if *version == 0 || usize::from(*tag_length) > MAX_TAG {
		return None;
	}
	let tag = rest.get(..usize::from(*tag_length))?;
	match source {
		0 | 1 => from_windows_id(u32::from_le_bytes([*a, *b, *c, *d])),
		3 => from_xkb(std::str::from_utf8(tag).ok()?),
		_ => None,
	}
}

/// `de` or `de(nodeadkeys)`.
fn from_xkb(tag: &str) -> Option<KeyboardLayout> {
	let (layout, variant) = match tag.split_once('(') {
		Some((layout, variant)) => (layout, variant.strip_suffix(')')?),
		None => (tag, ""),
	};
	// The names become part of file names in xkbcommon.
	let name = |text: &str| {
		text.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
	};
	(!layout.is_empty() && name(layout) && name(variant)).then(|| KeyboardLayout::new(layout, variant))
}

fn from_windows_id(id: u32) -> Option<KeyboardLayout> {
	WINDOWS_LAYOUTS
		.iter()
		.find(|(known, ..)| *known == id)
		.map(|(_, layout, variant)| KeyboardLayout::new(layout, variant))
}

/// Windows layout ids (KLID) with their XKB layout and variant.
const WINDOWS_LAYOUTS: &[(u32, &str, &str)] = &[
	(0x0000_0409, "us", ""),
	(0x0002_0409, "us", "intl"),
	(0x0001_0409, "us", "dvorak"),
	(0x0000_0809, "gb", ""),
	(0x0000_1809, "ie", ""),
	(0x0000_0407, "de", ""),
	(0x0000_0C07, "at", ""),
	(0x0000_0807, "ch", ""),
	(0x0000_100C, "ch", "fr"),
	(0x0000_040C, "fr", ""),
	(0x0000_080C, "be", ""),
	(0x0000_0813, "be", ""),
	(0x0000_0C0C, "ca", "fr-legacy"),
	(0x0000_1009, "ca", ""),
	(0x0001_1009, "ca", "multix"),
	(0x0000_0413, "nl", ""),
	(0x0000_040A, "es", ""),
	(0x0000_0C0A, "es", ""),
	(0x0000_080A, "latam", ""),
	(0x0000_0410, "it", ""),
	(0x0000_0816, "pt", ""),
	(0x0000_0416, "br", ""),
	(0x0001_0416, "br", ""),
	(0x0000_0406, "dk", ""),
	(0x0000_041D, "se", ""),
	(0x0000_0414, "no", ""),
	(0x0000_040B, "fi", ""),
	(0x0000_040F, "is", ""),
	(0x0000_0415, "pl", ""),
	(0x0000_0405, "cz", ""),
	(0x0000_041B, "sk", ""),
	(0x0000_040E, "hu", ""),
	(0x0000_0418, "ro", ""),
	(0x0001_0418, "ro", ""),
	(0x0000_041A, "hr", ""),
	(0x0000_0424, "si", ""),
	(0x0000_0425, "ee", ""),
	(0x0000_0426, "lv", ""),
	(0x0000_0427, "lt", ""),
	(0x0000_0408, "gr", ""),
	(0x0000_041F, "tr", ""),
	(0x0000_0419, "ru", ""),
	(0x0000_0422, "ua", ""),
	(0x0000_0402, "bg", ""),
	(0x0000_040D, "il", ""),
	(0x0000_0401, "ara", ""),
	(0x0000_0411, "jp", ""),
	(0x0000_0412, "kr", ""),
];

#[cfg(test)]
mod tests {
	use super::*;

	fn message(source: u8, id: u32, tag: &str) -> Vec<u8> {
		let mut body = vec![VERSION, source, tag.len() as u8, 0];
		body.extend(id.to_le_bytes());
		body.extend(tag.as_bytes());
		body
	}

	#[test]
	fn real_layouts_are_named_for_xkb() {
		let layout = |layout, variant| Some(KeyboardLayout::new(layout, variant));
		assert_eq!(decode(&message(3, 0, "fr")), layout("fr", ""));
		assert_eq!(decode(&message(3, 0, "de(nodeadkeys)")), layout("de", "nodeadkeys"));
		assert_eq!(decode(&message(1, 0x0000_0407, "00000407")), layout("de", ""));
		assert_eq!(decode(&message(0, 0x0002_0409, "")), layout("us", "intl"));
		// A later version appends.
		let mut later = message(3, 0, "de");
		later[0] = 2;
		later.extend([1, 2, 3]);
		assert_eq!(decode(&later), layout("de", ""));
	}

	#[test]
	fn languages_and_nonsense_change_nothing() {
		assert_eq!(decode(&message(2, 0, "de-DE")), None, "an on-screen keyboard's");
		assert_eq!(decode(&message(1, 0xDEAD, "")), None);
		assert_eq!(decode(&message(0, 0, "")), None);
		for tag in ["", "(x)", "de(", "../de", "de(a/b)", "de,us", "dé"] {
			assert_eq!(decode(&message(3, 0, tag)), None, "{tag}");
		}
		let mut old = message(3, 0, "de");
		old[0] = 0;
		assert_eq!(decode(&old), None);
		let mut short = message(3, 0, "de");
		short.pop();
		assert_eq!(decode(&short), None);
		assert_eq!(decode(&message(3, 0, &"d".repeat(MAX_TAG + 1))), None);
	}

	#[test]
	fn every_windows_layout_exists_in_xkb() {
		use smithay::input::keyboard::xkb;
		let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
		for (id, layout, variant) in WINDOWS_LAYOUTS {
			let flags = xkb::KEYMAP_COMPILE_NO_FLAGS;
			let keymap = xkb::Keymap::new_from_names(&context, "", "", layout, variant, None, flags);
			assert!(keymap.is_some(), "{id:#010x} {layout}({variant})");
		}
	}
}
