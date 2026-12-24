//! `zwp_text_input_v3`: native Wayland applications say when one of their text fields takes the
//! focus and what it is for. A client is told so, to open its own keyboard
//! ([`crate::session::stream::control::text_field`]).
//!
//! What the client types arrives as keys, as for every other application, so nothing is ever
//! committed through this protocol. Smithay's own implementation keeps the purpose of a field to
//! itself, for input methods.

use std::sync::{Mutex, PoisonError};

use smithay::reexports::wayland_protocols::wp::text_input::zv3::server::zwp_text_input_manager_v3::{
	self, ZwpTextInputManagerV3,
};
use smithay::reexports::wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{
	self, ContentHint, ContentPurpose, ZwpTextInputV3,
};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
	Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};
use tokio::sync::watch;

use super::state::MoonshineCompositor;
use crate::session::capture::text_field::{TextField, TextPurpose};

const VERSION: u32 = 1;

pub(crate) struct TextInputState {
	inputs: Vec<ZwpTextInputV3>,
	/// The surface with the keyboard focus.
	focused: Option<WlSurface>,
	field: watch::Sender<Option<TextField>>,
}

impl TextInputState {
	pub fn new(display: &DisplayHandle, field: watch::Sender<Option<TextField>>) -> Self {
		display.create_global::<MoonshineCompositor, ZwpTextInputManagerV3, _>(VERSION, ());
		Self {
			inputs: Vec::new(),
			focused: None,
			field,
		}
	}

	/// The keyboard focus moved to `surface`.
	pub fn focus(&mut self, surface: Option<WlSurface>) {
		if self.focused == surface {
			return;
		}
		let previous = std::mem::replace(&mut self.focused, surface);
		self.inputs.retain(Resource::is_alive);
		for input in &self.inputs {
			if let Some(previous) = previous.as_ref().filter(|surface| same_client(input, surface)) {
				// Leaving disables the input, without a request of the application.
				state_of(input).current = None;
				if previous.is_alive() {
					input.leave(previous);
				}
			}
			if let Some(surface) = self.focused.as_ref().filter(|surface| same_client(input, surface)) {
				input.enter(surface);
			}
		}
		self.publish();
	}

	fn publish(&self) {
		let focused = self.focused.as_ref();
		let field = self
			.inputs
			.iter()
			.filter(|input| input.is_alive() && focused.is_some_and(|surface| same_client(input, surface)))
			.find_map(|input| state_of(input).current);
		self.field
			.send_if_modified(|current| std::mem::replace(current, field) != field);
	}
}

fn same_client(input: &ZwpTextInputV3, surface: &WlSurface) -> bool {
	input.id().same_client_as(&surface.id())
}

/// Double-buffered state of one text input, applied on `commit`.
#[derive(Default)]
pub(crate) struct TextInputData(Mutex<InputState>);

#[derive(Default)]
struct InputState {
	/// The field, while the input is enabled.
	current: Option<TextField>,
	pending: Option<TextField>,
}

fn state_of(input: &ZwpTextInputV3) -> std::sync::MutexGuard<'_, InputState> {
	input
		.data::<TextInputData>()
		.expect("every text input is made with its data")
		.0
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
}

impl GlobalDispatch<ZwpTextInputManagerV3, ()> for MoonshineCompositor {
	fn bind(
		_: &mut Self,
		_: &DisplayHandle,
		_: &Client,
		resource: New<ZwpTextInputManagerV3>,
		_: &(),
		data_init: &mut DataInit<'_, Self>,
	) {
		data_init.init(resource, ());
	}
}

impl Dispatch<ZwpTextInputManagerV3, ()> for MoonshineCompositor {
	fn request(
		state: &mut Self,
		_: &Client,
		_: &ZwpTextInputManagerV3,
		request: zwp_text_input_manager_v3::Request,
		_: &(),
		_: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		if let zwp_text_input_manager_v3::Request::GetTextInput { id, .. } = request {
			let input = data_init.init(id, TextInputData::default());
			let inputs = &mut state.text_input;
			if let Some(surface) = inputs.focused.as_ref().filter(|surface| same_client(&input, surface)) {
				input.enter(surface);
			}
			inputs.inputs.push(input);
		}
	}
}

impl Dispatch<ZwpTextInputV3, TextInputData> for MoonshineCompositor {
	fn request(
		state: &mut Self,
		_: &Client,
		input: &ZwpTextInputV3,
		request: zwp_text_input_v3::Request,
		_: &TextInputData,
		_: &DisplayHandle,
		_: &mut DataInit<'_, Self>,
	) {
		use zwp_text_input_v3::Request;
		match request {
			// Enabling again describes another field.
			Request::Enable => state_of(input).pending = Some(TextField::default()),
			Request::Disable => state_of(input).pending = None,
			Request::SetContentType { hint, purpose } => {
				if let Some(pending) = &mut state_of(input).pending {
					*pending = field(hint, purpose);
				}
			},
			Request::Commit => {
				let mut input = state_of(input);
				input.current = input.pending;
				drop(input);
				state.text_input.publish();
			},
			_ => {},
		}
	}

	fn destroyed(state: &mut Self, _: ClientId, input: &ZwpTextInputV3, _: &TextInputData) {
		state.text_input.inputs.retain(|other| other != input);
		state.text_input.publish();
	}
}

fn field(hint: WEnum<ContentHint>, purpose: WEnum<ContentPurpose>) -> TextField {
	let hint = hint.into_result().unwrap_or(ContentHint::None);
	let purpose = match purpose.into_result().unwrap_or(ContentPurpose::Normal) {
		ContentPurpose::Digits => TextPurpose::Digits,
		ContentPurpose::Number => TextPurpose::Number,
		ContentPurpose::Phone => TextPurpose::Phone,
		ContentPurpose::Url => TextPurpose::Url,
		ContentPurpose::Email => TextPurpose::Email,
		ContentPurpose::Password | ContentPurpose::Pin => TextPurpose::Password,
		ContentPurpose::Terminal => TextPurpose::Terminal,
		_ => TextPurpose::Normal,
	};
	TextField {
		purpose,
		multiline: hint.contains(ContentHint::Multiline),
		sensitive: purpose == TextPurpose::Password
			|| hint.intersects(ContentHint::HiddenText | ContentHint::SensitiveData),
		lowercase: hint.contains(ContentHint::Lowercase),
	}
}
