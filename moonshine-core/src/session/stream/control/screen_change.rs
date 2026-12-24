//! Screen change (control message 0x555E): a foldable says which of its two screens it plays on
//! now, and the host answers whether the picture has that screen's size.
//!
//! The client named both sizes at launch (`rlScreenChange=1&rlOtherScreen=WxH`). It changes the
//! picture first, with a mode request (0x5532), so the picture already has the size when this
//! message comes, and the host only confirms it. From upstream Moonshine (93b08d7a).
//!
//! Every message has 12 bytes, little-endian: version u8 (1), kind u8 (1 select, 2 cancel, 3
//! result), screen u8 (0 the launch's, 1 the other, 255 none), reason u8, serial u32 (not 0),
//! width u16 and height u16.

/// Control message type of the requests and results.
pub(crate) const MESSAGE_TYPE: u16 = 0x555e;
/// `ScreenChangeVersion` in `/serverinfo`.
pub(crate) const VERSION: u8 = 1;

const SELECT: u8 = 1;
const RESULT: u8 = 3;
const NO_SCREEN: u8 = 255;
/// Reasons of a result.
const APPLIED: u8 = 0;
const VIDEO_MISMATCH: u8 = 6;

/// The answer to a request, for a picture of `size`. A cancel gets none: every selection was
/// answered when it came.
pub(super) fn answer(body: &[u8], size: (u32, u32)) -> Option<[u8; 12]> {
	let body: &[u8; 12] = body.try_into().ok()?;
	let [VERSION, SELECT, screen @ (0 | 1), 0, serial @ .., _, _, _, _] = body else {
		return None;
	};
	let word = |at: usize| u16::from_le_bytes([body[at], body[at + 1]]);
	let shown = (word(8), word(10));
	if *serial == [0; 4] || shown.0 == 0 || shown.1 == 0 {
		return None;
	}
	let mut answer = [0; 12];
	(answer[0], answer[1]) = (VERSION, RESULT);
	answer[4..8].copy_from_slice(serial);
	if size == (shown.0.into(), shown.1.into()) {
		(answer[2], answer[3]) = (*screen, APPLIED);
		answer[8..].copy_from_slice(&body[8..]);
	} else {
		(answer[2], answer[3]) = (NO_SCREEN, VIDEO_MISMATCH);
	}
	Some(answer)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The other screen, 2000x1800 (0x07d0 x 0x0708), with serial 5.
	const SELECT_OTHER: [u8; 12] = [1, 1, 1, 0, 5, 0, 0, 0, 0xd0, 0x07, 0x08, 0x07];

	#[test]
	fn a_picture_of_the_screens_size_is_confirmed() {
		assert_eq!(
			answer(&SELECT_OTHER, (2000, 1800)),
			Some([1, 3, 1, 0, 5, 0, 0, 0, 0xd0, 0x07, 0x08, 0x07])
		);
		assert_eq!(
			answer(&SELECT_OTHER, (1920, 1080)),
			Some([1, 3, 255, 6, 5, 0, 0, 0, 0, 0, 0, 0])
		);
	}

	#[test]
	fn other_messages_get_no_answer() {
		for (at, value) in [(0, 2), (1, 2), (1, 3), (2, 2), (3, 1), (4, 0)] {
			let mut body = SELECT_OTHER;
			body[at] = value;
			assert_eq!(answer(&body, (2000, 1800)), None, "byte {at} = {value}");
		}
		assert_eq!(answer(&SELECT_OTHER[..11], (2000, 1800)), None);
	}
}
