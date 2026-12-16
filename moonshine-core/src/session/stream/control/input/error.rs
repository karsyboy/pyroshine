//! Input events that are not applied.

/// Why an input event of the client was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum InputError {
	#[error("{event} takes {expected} bytes, not {got}")]
	Truncated {
		event: &'static str,
		expected: usize,
		got: usize,
	},
	#[error("unknown {what} {value:#x}")]
	Unknown { what: &'static str, value: u32 },
	#[error("{0} has a value that is not finite")]
	NotFinite(&'static str),
	#[error("the text is empty or not UTF-8")]
	Text,
	/// Some clients emit null or unmapped keyboard packets while handling
	/// touch input. They do not represent a key and must not flood the logs.
	#[error("no key")]
	NoKey,
}

/// The first `N` bytes of an event's payload; newer clients may send more.
pub(super) fn payload<'a, const N: usize>(event: &'static str, buffer: &'a [u8]) -> Result<&'a [u8; N], InputError> {
	buffer.first_chunk().ok_or(InputError::Truncated {
		event,
		expected: N,
		got: buffer.len(),
	})
}
