//! A client's request for another size or frame rate during its stream (control message `0x5532`).
//!
//! The control stream reads it and the session manager, which owns the output and the encoder,
//! carries it out ([`super::manager`]).

use super::ids::AuthorizationGeneration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ModeRequest {
	pub width: u32,
	pub height: u32,
	pub fps: u32,
}

impl ModeRequest {
	pub(crate) const MESSAGE_TYPE: u16 = 0x5532;

	/// `None` for a request outside the protocol's limits.
	pub(crate) fn decode(body: &[u8]) -> Option<Self> {
		let body: &[u8; 12] = body.first_chunk()?;
		let side = |at: usize| {
			let side = u32::from(u16::from_le_bytes([body[at], body[at + 1]]));
			((256..=8192).contains(&side) && side.is_multiple_of(2)).then_some(side)
		};
		let fps_millihz = u32::from_le_bytes([body[8], body[9], body[10], body[11]]);
		(body[0] == 1 && (10_000..=500_000).contains(&fps_millihz)).then_some(())?;
		Some(Self {
			width: side(2)?,
			height: side(4)?,
			// Outputs and encoders run at whole rates.
			fps: (fps_millihz + 500) / 1000,
		})
	}
}

/// The newest request of a session's client, with its authorization.
pub(crate) type NewestRequest = Option<(AuthorizationGeneration, ModeRequest)>;

#[cfg(test)]
mod tests {
	use super::*;

	fn request(version: u8, width: u16, height: u16, fps_millihz: u32) -> Vec<u8> {
		let mut body = vec![version, 0];
		body.extend(width.to_le_bytes());
		body.extend(height.to_le_bytes());
		body.extend([0, 0]);
		body.extend(fps_millihz.to_le_bytes());
		body
	}

	#[test]
	fn requests_are_checked() {
		let mode = |width, height, fps| Some(ModeRequest { width, height, fps });
		assert_eq!(
			ModeRequest::decode(&request(1, 1920, 1080, 59_940)),
			mode(1920, 1080, 60)
		);
		assert_eq!(
			ModeRequest::decode(&request(1, 256, 8192, 500_000)),
			mode(256, 8192, 500)
		);
		for (version, width, height, fps) in [
			(2, 1920, 1080, 60_000),
			(1, 1921, 1080, 60_000),
			(1, 1920, 254, 60_000),
			(1, 8194, 1080, 60_000),
			(1, 1920, 1080, 9_999),
		] {
			assert_eq!(ModeRequest::decode(&request(version, width, height, fps)), None);
		}
		assert_eq!(ModeRequest::decode(&request(1, 1920, 1080, 60_000)[..11]), None);
	}
}
