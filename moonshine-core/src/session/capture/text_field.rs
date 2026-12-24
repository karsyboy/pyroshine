//! The text field that has the keyboard focus, for a client that opens its own keyboard for it.

/// What an application says about its text field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TextField {
	pub purpose: TextPurpose,
	pub multiline: bool,
	/// What is typed must not be shown or remembered.
	pub sensitive: bool,
	/// The application prefers lower case.
	pub lowercase: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TextPurpose {
	#[default]
	Normal,
	/// 0 to 9.
	Digits,
	/// With a sign and a decimal point.
	Number,
	Phone,
	Url,
	Email,
	Password,
	Terminal,
}
