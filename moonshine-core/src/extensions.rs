//! What this host advertises beyond stock Moonlight, as Nightjar and the hosts
//! of the Sunshine family define it.
//!
//! A client learns about an extension from `/serverinfo` ([`serverinfo_fields`])
//! or from DESCRIBE ([`describe_lines`]), and may then wait for the host's
//! answer or turn its own handling off. Both are built here so they cannot
//! disagree, and only for messages the control stream handles
//! (`control::protocol` has the test).

use crate::hardware_metrics;
use crate::session::capture::phase_lock;
use crate::session::stream::control::input::gamepad::ControllerIdentity;
use crate::session::stream::control::{cursor, launch_curtain, overlay, pause};
use crate::session::stream::video::pipeline_rates;

/// What depends on the session a DESCRIBE answers for.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SessionOffers {
	/// Game Mode draws its own output: it owns the capture clock (display phase
	/// lock) and can leave the pointer out of the picture.
	pub game_mode: bool,
	/// The launched application can be paused.
	pub pause: bool,
	/// The client asked how far the application's start is.
	pub launch_curtain: bool,
}

/// The Rubylight control messages a client may send to a session with `offers`.
/// Clients send them only when they are listed.
pub(crate) fn control_messages(offers: SessionOffers) -> Vec<u16> {
	// The statistics overlay.
	let mut messages = vec![overlay::HOST_TIMING, overlay::CLOCK_SYNC, pipeline_rates::MESSAGE_TYPE];
	if offers.game_mode {
		messages.push(phase_lock::REPORT_MESSAGE_TYPE);
		messages.push(cursor::REQUEST);
	}
	if offers.pause {
		messages.push(pause::MESSAGE_TYPE);
	}
	messages
}

/// The extension lines of a DESCRIBE answer, each ending in CRLF.
pub(crate) fn describe_lines(offers: SessionOffers) -> String {
	// A client asks for positions only when the host's own message is listed too.
	let positions = offers.game_mode.then_some(cursor::POSITION);
	let launch = offers.launch_curtain.then_some(launch_curtain::MESSAGE_TYPE);
	let ids: Vec<_> = control_messages(offers)
		.into_iter()
		.chain(positions)
		.chain(launch)
		.map(|id| format!("{id:#06x}"))
		.collect();
	// `captureTiming`: a client that opts in finds each frame's capture time
	// after the frame header (`FrameInfo::capture_time`).
	format!("a=x-rl-control:{}\r\na=x-ss-video.captureTiming:1\r\n", ids.join(","))
}

/// The extension elements of every `/serverinfo`. A client asks for the launch
/// curtain only when the host has it (`curtain`).
pub(crate) fn serverinfo_fields(curtain: bool) -> String {
	let curtain = if curtain {
		format!(
			"<LaunchCurtainVersion>{}</LaunchCurtainVersion>",
			launch_curtain::VERSION
		)
	} else {
		String::new()
	};
	// Nightjar then names each controller's USB identity before its arrival,
	// from which the native virtual models are chosen.
	format!(
		"<ControllerIdentityVersion>{}</ControllerIdentityVersion>\
		 <CursorShapeVersion>{}</CursorShapeVersion>\
		 <HardwareMetricsVersion>{}</HardwareMetricsVersion>\
		 <PipelineRatesVersion>{}</PipelineRatesVersion>\
		 <QuickSuspendVersion>{}</QuickSuspendVersion>{curtain}",
		ControllerIdentity::VERSION,
		cursor::VERSION,
		hardware_metrics::VERSION,
		pipeline_rates::VERSION,
		pause::VERSION,
	)
}
