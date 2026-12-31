//! What the server says about its sinks and what plays on them.
//!
//! The `pulseaudio` crate's own types refuse a whole list for one value that they do not know: the
//! state of a sink that is being made or has failed, and TrueHD and DTS-HD among the formats of an
//! HDMI output. These skip what routing does not need, whatever its value.

use std::ffi::{CStr, CString};

use pulseaudio::protocol::{
	ChannelMap, ChannelVolume, Props, ProtocolError, SampleSpec, Tag, TagStructRead, TagStructReader, Volume,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Sink {
	pub index: u32,
	pub name: String,
	pub module: Option<u32>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Playback {
	pub index: u32,
	pub sink: u32,
	/// Tells one stream from another that gets the same index later. It is in recovery journals.
	pub key: String,
}

/// An answer with any number of `T`.
pub(super) struct List<T>(pub Vec<T>);

impl<T: TagStructRead> TagStructRead for List<T> {
	fn read(ts: &mut TagStructReader<'_>, version: u16) -> Result<Self, ProtocolError> {
		let mut items = Vec::new();
		while ts.has_data_left()? {
			items.push(T::read(ts, version)?);
		}
		Ok(Self(items))
	}
}

impl TagStructRead for Sink {
	fn read(ts: &mut TagStructReader<'_>, version: u16) -> Result<Self, ProtocolError> {
		let index = ts.read_u32()?;
		let name = text(ts.read_string()?);
		ts.read_string()?; // description
		ts.read::<SampleSpec>()?;
		ts.read::<ChannelMap>()?;
		let module = ts.read_index()?;
		ts.read::<ChannelVolume>()?;
		ts.read_bool()?; // muted
		ts.read_u32()?; // monitor source
		ts.read_string()?; // its name
		ts.read_usec()?; // latency
		ts.read_string()?; // driver
		ts.read_u32()?; // flags
		ts.read::<Props>()?;
		ts.read_usec()?; // configured latency
		if version >= 15 {
			ts.read::<Volume>()?; // base volume
			ts.read_u32()?; // state
			ts.read_u32()?; // volume steps
			ts.read_u32()?; // card
		}
		if version >= 16 {
			for _ in 0..ts.read_u32()? {
				ts.read_string()?; // port
				ts.read_string()?; // description
				ts.read_u32()?; // priority
				if version >= 24 {
					ts.read_u32()?; // availability
				}
				if version >= 34 {
					ts.read_string()?; // availability group
					ts.read_u32()?; // type
				}
			}
			ts.read_string()?; // active port
		}
		if version >= 21 {
			for _ in 0..ts.read_u8()? {
				skip_format(ts)?;
			}
		}
		Ok(Self { index, name, module })
	}
}

impl TagStructRead for Playback {
	fn read(ts: &mut TagStructReader<'_>, version: u16) -> Result<Self, ProtocolError> {
		let index = ts.read_u32()?;
		ts.read_string()?; // name
		ts.read_u32()?; // module
		let client = ts.read_index()?;
		let sink = ts.read_u32()?;
		ts.read::<SampleSpec>()?;
		ts.read::<ChannelMap>()?;
		ts.read::<ChannelVolume>()?;
		ts.read_usec()?; // latency of the buffer
		ts.read_usec()?; // latency of the sink
		ts.read_string()?; // resampling method
		ts.read_string()?; // driver
		ts.read_bool()?; // muted
		let props = ts.read::<Props>()?;
		if version >= 19 {
			ts.read_bool()?; // corked
		}
		if version >= 20 {
			ts.read_bool()?; // has a volume
			ts.read_bool()?; // that can be set
		}
		if version >= 21 {
			skip_format(ts)?;
		}
		let serial = property(&props, c"object.serial");
		let pid = property(&props, c"application.process.id");
		Ok(Self {
			index,
			sink,
			key: format!("{index}:{client:?}:{serial}:{pid}"),
		})
	}
}

fn skip_format(ts: &mut TagStructReader<'_>) -> Result<(), ProtocolError> {
	if ts.read_tag()? != Tag::FormatInfo {
		return Err(ProtocolError::Invalid("expected a format".into()));
	}
	ts.read_u8()?; // encoding
	ts.read::<Props>()?;
	Ok(())
}

fn text(string: Option<CString>) -> String {
	string.unwrap_or_default().to_string_lossy().into_owned()
}

/// A property that is text, or nothing.
fn property<'a>(props: &'a Props, name: &CStr) -> &'a str {
	props
		.get_bytes(name)
		.and_then(|value| CStr::from_bytes_with_nul(value).ok()?.to_str().ok())
		.unwrap_or_default()
}

#[cfg(test)]
mod tests {
	use pulseaudio::protocol::port_info::{PortAvailable, PortDirection, PortInfo, PortType};
	use pulseaudio::protocol::{
		FormatEncoding, FormatInfo, MAX_VERSION, MIN_VERSION, SinkInfo, SinkInputInfo, SinkState, TagStructWrite,
		TagStructWriter,
	};

	use super::*;

	fn write<T: TagStructWrite>(value: &T, version: u16) -> Vec<u8> {
		let mut bytes = Vec::new();
		TagStructWriter::new(&mut bytes, version).write(value).unwrap();
		bytes
	}

	fn read<T: TagStructRead>(mut bytes: &[u8], version: u16) -> Vec<T> {
		let List(items) = List::read(&mut TagStructReader::new(&mut bytes, version), version).unwrap();
		items
	}

	fn sink(index: u32, name: &CStr, module: Option<u32>) -> SinkInfo {
		SinkInfo {
			index,
			name: name.into(),
			owner_module_index: module,
			state: SinkState::Idle,
			ports: vec![PortInfo {
				name: c"hdmi-output".into(),
				port_type: PortType::Hdmi,
				description: None,
				dir: PortDirection::Input,
				priority: 5,
				available: PortAvailable::Yes,
				availability_group: Some(c"group".into()),
			}],
			formats: vec![
				FormatInfo::new(FormatEncoding::Pcm),
				FormatInfo::new(FormatEncoding::Mpeg2Iec61937),
			],
			..Default::default()
		}
	}

	#[test]
	fn lists_are_read_in_every_version_of_the_protocol() {
		for version in MIN_VERSION..=MAX_VERSION {
			let sinks = vec![sink(3, c"hdmi", Some(9)), sink(4, c"speakers", None)];
			assert_eq!(
				read::<Sink>(&write(&sinks, version), version),
				[
					Sink {
						index: 3,
						name: "hdmi".into(),
						module: Some(9)
					},
					Sink {
						index: 4,
						name: "speakers".into(),
						module: None
					},
				],
				"version {version}"
			);

			let mut known = SinkInputInfo {
				index: 5,
				client_index: Some(8),
				sink_index: 4,
				..Default::default()
			};
			known.props.set_bytes(c"object.serial", b"77\0");
			known.props.set_bytes(c"application.process.id", b"1234\0");
			let mut unknown = SinkInputInfo {
				index: 6,
				sink_index: 3,
				..Default::default()
			};
			unknown.props.set_bytes(c"object.serial", b"not text");
			assert_eq!(
				read::<Playback>(&write(&vec![known, unknown], version), version),
				[
					Playback {
						index: 5,
						sink: 4,
						key: "5:Some(8):77:1234".into()
					},
					Playback {
						index: 6,
						sink: 3,
						key: "6:None::".into()
					},
				],
				"version {version}"
			);
		}
	}

	/// A sink that is being made, or has failed, and an HDMI output with TrueHD.
	#[test]
	fn values_that_the_crate_does_not_know_do_not_hide_the_sinks() {
		let mut bytes = write(&vec![sink(3, c"hdmi", None), sink(4, c"speakers", None)], MAX_VERSION);
		// The state is after the base volume, and the encoding after the tag of a format.
		let state = bytes
			.windows(10)
			.position(|part| part[0] == b'V' && part[5..] == [b'L', 0, 0, 0, 1]);
		bytes[state.unwrap() + 6..][..4].copy_from_slice(&(-2i32).to_be_bytes());
		let encoding = bytes.windows(3).position(|part| part == [b'f', b'B', 6]);
		bytes[encoding.unwrap() + 2] = 7;
		let names: Vec<String> = read::<Sink>(&bytes, MAX_VERSION)
			.into_iter()
			.map(|sink| sink.name)
			.collect();
		assert_eq!(names, ["hdmi", "speakers"]);
	}
}
