//! Nightjar's Quick Suspend: the client pauses and resumes the game
//! (control message `0x554B`, both ways; its `rubylight-protocol::quick_suspend`
//! is the reference).
//!
//! Every frame starts with a version, a kind, reserved flags (u16) and a request
//! id (u32), little-endian. The host answers a request with its id, and reports
//! any other change with id 0.

use std::time::SystemTime;

use super::overlay::Message;
use crate::sandbox::FreezeError;
use crate::session::pause::{GamePause, Paused};

pub(crate) const MESSAGE_TYPE: u16 = 0x554B;
/// `QuickSuspendVersion` in `/serverinfo`, and the version of a frame.
pub(crate) const VERSION: u8 = 1;

const REQUEST: u8 = 1;
const STATE: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Operation {
	Query,
	Pause,
	Resume,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PauseRequest {
	pub(super) id: u32,
	pub(super) operation: Operation,
}

impl PauseRequest {
	pub(super) fn decode(body: &[u8]) -> Option<Self> {
		let [VERSION, REQUEST, _, _, a, b, c, d, operation, ..] = *body else {
			return None;
		};
		Some(Self {
			id: u32::from_le_bytes([a, b, c, d]),
			operation: match operation {
				1 => Operation::Query,
				2 => Operation::Pause,
				3 => Operation::Resume,
				_ => return None,
			},
		})
	}

	/// Do what the client asks, and the answer to it.
	pub(super) async fn carry_out(self, game: &GamePause) -> Message {
		let result = match self.operation {
			Operation::Query => Ok(()),
			Operation::Pause => game.pause().await.map(drop),
			Operation::Resume => game.resume().await,
		};
		match result {
			Ok(()) => state_message(self.id, game.state()),
			Err(error) => {
				tracing::warn!(%error, operation = ?self.operation, "The client's request to pause or resume the game failed");
				refusal(self.id, &error)
			},
		}
	}
}

/// The game runs, or is paused.
pub(super) fn state_message(request: u32, paused: Option<Paused>) -> Message {
	const READY: u8 = 1;
	const SUSPENDED: u8 = 2;
	let state = if paused.is_some() { SUSPENDED } else { READY };
	encode(request, state, 0, paused)
}

/// The request changed nothing.
fn refusal(request: u32, error: &FreezeError) -> Message {
	const REFUSED: u8 = 4;
	const NO_GAME_PROCESS: u8 = 2;
	const SYSTEM_ERROR: u8 = 11;
	let reason = match error {
		FreezeError::Unavailable => NO_GAME_PROCESS,
		FreezeError::TimedOut | FreezeError::Io(_) => SYSTEM_ERROR,
	};
	encode(request, REFUSED, reason, None)
}

/// The state, a reason, how many processes are paused (u16) and since when
/// (u64, Unix milliseconds).
fn encode(request: u32, state: u8, reason: u8, paused: Option<Paused>) -> Message {
	let processes = paused.map_or(0, |paused| u16::try_from(paused.processes).unwrap_or(u16::MAX));
	let since = paused
		.and_then(|paused| paused.since.duration_since(SystemTime::UNIX_EPOCH).ok())
		.map_or(0, |since| since.as_millis() as u64);
	let mut body = Vec::with_capacity(20);
	body.extend([VERSION, STATE, 0, 0]);
	body.extend(request.to_le_bytes());
	body.extend([state, reason]);
	body.extend(processes.to_le_bytes());
	body.extend(since.to_le_bytes());
	Message {
		message_type: MESSAGE_TYPE,
		body,
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;

	#[test]
	fn requests_parse_as_nightjar_encodes_them() {
		let request = |operation| PauseRequest::decode(&[1, 1, 0, 0, 7, 0, 0, 0, operation, 0xAA]);
		assert_eq!(
			request(2),
			Some(PauseRequest {
				id: 7,
				operation: Operation::Pause
			})
		);
		assert_eq!(request(1).map(|request| request.operation), Some(Operation::Query));
		assert_eq!(request(3).map(|request| request.operation), Some(Operation::Resume));
		assert_eq!(request(4), None);
		for unreadable in [
			&[1, 1, 0, 0, 7, 0, 0, 0][..],
			&[2, 1, 0, 0, 7, 0, 0, 0, 2],
			&[1, 2, 0, 0, 7, 0, 0, 0, 2],
		] {
			assert_eq!(PauseRequest::decode(unreadable), None);
		}
	}

	#[test]
	fn states_carry_the_pause() {
		assert_eq!(
			state_message(9, None).body,
			[1, 2, 0, 0, 9, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
		);
		let paused = Paused {
			processes: 3,
			since: SystemTime::UNIX_EPOCH + Duration::from_millis(0x0102),
		};
		assert_eq!(
			state_message(0, Some(paused)).body,
			[1, 2, 0, 0, 0, 0, 0, 0, 2, 0, 3, 0, 2, 1, 0, 0, 0, 0, 0, 0]
		);
	}

	#[tokio::test]
	async fn a_game_that_cannot_be_paused_is_refused_and_runs_on() {
		let game = GamePause::new("no-such-application");
		let request = PauseRequest {
			id: 5,
			operation: Operation::Pause,
		};
		let answer = request.carry_out(&game).await;
		assert_eq!(answer.body[4..10], [5, 0, 0, 0, 4, 2]);
		assert_eq!(game.state(), None);
	}
}
