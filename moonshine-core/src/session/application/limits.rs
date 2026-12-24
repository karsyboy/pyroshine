//! Limits of an application's stream, whatever the client asks for.

use serde::{Deserialize, Serialize};

use crate::clients::settings::BITRATE_LIMITS;
use crate::session::frame_limit::validate_fps;

/// `stream_max_bitrate_kbps`, `stream_max_size`, `stream_max_fps` and `stream_sdr_only` of an
/// application. Where a client's settings limit the same, the stricter one counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamLimits {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stream_max_bitrate_kbps: Option<u32>,

	/// The largest screen the application gets. The stream keeps the size that the client asked
	/// for, because clients set their decoders up for it; the encoder enlarges the picture.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stream_max_size: Option<ScreenSize>,

	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stream_max_fps: Option<u32>,

	/// The application and its stream are SDR.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub stream_sdr_only: bool,
}

/// Written `1920x1080`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ScreenSize {
	width: u32,
	height: u32,
}

impl TryFrom<String> for ScreenSize {
	type Error = String;

	fn try_from(text: String) -> Result<Self, String> {
		const EDGE: std::ops::RangeInclusive<u32> = 240..=16_384;
		let edges = text
			.split_once(['x', 'X'])
			.and_then(|(width, height)| Some((width.trim().parse().ok()?, height.trim().parse().ok()?)))
			.filter(|(width, height)| EDGE.contains(width) && EDGE.contains(height));
		let (width, height) = edges.ok_or_else(|| {
			let (least, most) = (EDGE.start(), EDGE.end());
			format!("\"{text}\" is not a size such as 1920x1080 (each edge {least}–{most})")
		})?;
		Ok(Self { width, height })
	}
}

impl From<ScreenSize> for String {
	fn from(size: ScreenSize) -> Self {
		format!("{}x{}", size.width, size.height)
	}
}

impl StreamLimits {
	pub(crate) fn validate(&self, owner: &str) -> Result<(), String> {
		if let Some(limit) = self.stream_max_bitrate_kbps
			&& !BITRATE_LIMITS.contains(&limit)
		{
			let (least, most) = (BITRATE_LIMITS.start(), BITRATE_LIMITS.end());
			return Err(format!("stream_max_bitrate_kbps of {owner} must be {least}–{most}"));
		}
		match self.stream_max_fps {
			Some(fps) => validate_fps(&format!("stream_max_fps of {owner}"), fps),
			None => Ok(()),
		}
	}

	pub(crate) fn fps(&self, fps: u32) -> u32 {
		self.stream_max_fps.map_or(fps, |limit| fps.min(limit))
	}

	/// As much of `bitrate`, in bit/s, as the stream may have.
	pub(crate) fn bitrate(&self, bitrate: usize) -> usize {
		self.stream_max_bitrate_kbps
			.map_or(bitrate, |limit| bitrate.min(limit as usize * 1000))
	}

	pub(crate) fn allows_hdr(&self) -> bool {
		!self.stream_sdr_only
	}

	/// The application's screen in a stream of `width` by `height`: the largest of that shape
	/// within the limit, which is turned for a stream that is higher than wide.
	pub(crate) fn screen(&self, width: u32, height: u32) -> (u32, u32) {
		let Some(limit) = self.stream_max_size else {
			return (width, height);
		};
		let (long, short) = (limit.width.max(limit.height), limit.width.min(limit.height));
		let (max_width, max_height) = if width >= height { (long, short) } else { (short, long) };
		if width <= max_width && height <= max_height {
			return (width, height);
		}
		let scale = (f64::from(max_width) / f64::from(width)).min(f64::from(max_height) / f64::from(height));
		let edge = |length: u32| ((f64::from(length) * scale).round() as u32 & !1).max(2);
		(edge(width), edge(height))
	}

	/// What the PC has set, by the names that Nightjar lists for a game.
	pub(crate) fn names(&self) -> Vec<&'static str> {
		[
			(self.stream_max_bitrate_kbps.is_some(), "max_bitrate"),
			(self.stream_max_size.is_some(), "resolution"),
			(self.stream_max_fps.is_some(), "fps"),
			(!self.allows_hdr(), "hdr"),
		]
		.into_iter()
		.filter_map(|(set, name)| set.then_some(name))
		.collect()
	}
}

#[cfg(test)]
mod tests {
	use crate::session::application::ApplicationConfig;

	fn parse(settings: &str) -> Result<ApplicationConfig, toml::de::Error> {
		toml::from_str(&format!("title = \"Desktop\"\ncommand = [\"x\"]\n{settings}"))
	}

	#[test]
	fn limits_only_lower() {
		let settings = "stream_max_bitrate_kbps = 20000\nstream_max_size = \"1920x1080\"\n\
		                stream_max_fps = 60\nstream_sdr_only = true";
		let application = parse(settings).unwrap();
		let limits = application.stream_limits;
		assert_eq!(limits.validate("x"), Ok(()));
		assert_eq!((limits.fps(120), limits.fps(30)), (60, 30));
		assert_eq!(
			(limits.bitrate(80_000_000), limits.bitrate(1_000_000)),
			(20_000_000, 1_000_000)
		);
		assert!(!limits.allows_hdr());
		assert_eq!(limits.names(), ["max_bitrate", "resolution", "fps", "hdr"]);
		let written = toml::to_string(&application).unwrap();
		assert_eq!(toml::from_str::<ApplicationConfig>(&written).unwrap(), application);
	}

	#[test]
	fn the_screen_keeps_the_shape_of_the_stream() {
		let limits = parse("stream_max_size = \"1920x1080\"").unwrap().stream_limits;
		for (stream, screen) in [
			((1280, 720), (1280, 720)),
			((1920, 1080), (1920, 1080)),
			((3840, 2160), (1920, 1080)),
			((2560, 1600), (1728, 1080)),
			((3440, 1440), (1920, 804)),
			// A phone held upright.
			((1080, 2400), (864, 1920)),
			((720, 1280), (720, 1280)),
		] {
			assert_eq!(limits.screen(stream.0, stream.1), screen, "{stream:?}");
		}
	}

	#[test]
	fn without_limits_nothing_changes_and_nothing_is_written() {
		let application = parse("").unwrap();
		let limits = application.stream_limits;
		assert_eq!(
			(limits.fps(240), limits.bitrate(7), limits.screen(7, 9)),
			(240, 7, (7, 9))
		);
		assert!(limits.allows_hdr() && limits.names().is_empty());
		assert!(!toml::to_string(&application).unwrap().contains("stream_"));
	}

	#[test]
	fn values_without_a_meaning_are_refused() {
		for size in ["1920", "0x0", "1920x99999", "x", "-1920x1080", "wide"] {
			assert!(parse(&format!("stream_max_size = \"{size}\"")).is_err(), "{size}");
		}
		for settings in ["stream_max_fps = 5", "stream_max_bitrate_kbps = 1"] {
			assert!(
				parse(settings).unwrap().stream_limits.validate("x").is_err(),
				"{settings}"
			);
		}
	}
}
