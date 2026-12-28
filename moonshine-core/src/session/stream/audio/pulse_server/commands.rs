//! Answers the commands of PulseAudio's native protocol.

use std::ffi::CString;
use std::time::SystemTime;

use pulseaudio::protocol::{self as pulse, Command, PulseError};

use super::Error;
use super::client::{Client, ClientWriter};
use super::dyn_buffer::DynPlaybackBuffer;
use super::format::{
	cvolume_to_linear, format_info, is_supported_format, linear_to_cvolume, sample_spec_from_format,
	validate_sample_spec,
};
use super::playback::{PlaybackStream, StreamState, configure_buffer, write_request_message};
use super::record::{self, RecordStream};
use super::server_state::{SINK_NAME, ServerState};

/// Latency of the virtual sink reported to clients, in microseconds.
const SINK_LATENCY_US: u64 = 10_000;
/// The only sink's index.
const SINK_INDEX: u32 = 1;

pub(super) fn handle_command(
	client: &mut Client,
	server: &mut ServerState,
	seq: u32,
	command: Command,
) -> Result<(), Error> {
	tracing::trace!("got command [{}]: {:#?}", seq, command);
	match command {
		// The connection, and the devices it can use.
		Command::Auth(params) => {
			client.protocol_version = params.version.min(pulse::MAX_VERSION);
			tracing::trace!("client protocol version: {}", client.protocol_version);
			let reply = pulse::AuthReply {
				version: pulse::MAX_VERSION,
				..Default::default()
			};
			client.reply(seq, &reply)
		},
		Command::SetClientName(_) => client.reply(seq, &pulse::SetClientNameReply { client_id: client.id }),
		Command::GetServerInfo => client.reply(seq, &server.server_info),
		Command::GetClientInfo(index) => client.reply(
			seq,
			&pulse::ClientInfo {
				index,
				..Default::default()
			},
		),
		Command::GetClientInfoList => client.reply(seq, &pulse::ClientInfoList::new()),
		Command::GetCardInfo(_) => client.refuse(seq, PulseError::NoEntity),
		Command::GetCardInfoList => client.reply(seq, &Vec::<pulse::CardInfo>::new()),
		Command::GetModuleInfoList => client.reply(seq, &pulse::ModuleInfoList::new()),
		Command::GetSampleInfoList => client.reply(seq, &pulse::SampleInfoList::new()),
		Command::Stat => client.reply(seq, &pulse::StatInfo::default()),
		Command::Subscribe(_) => client.ack(seq),
		Command::Extension(_) => client.refuse(seq, PulseError::NoExtension),

		// The sink.
		Command::GetSinkInfo(_) => client.reply(seq, &server.sink),
		Command::GetSinkInfoList => client.reply(seq, &vec![server.sink.clone()]),
		Command::LookupSink(name) if name.as_c_str() == SINK_NAME => client.reply(seq, &pulse::LookupReply(SINK_INDEX)),
		Command::LookupSink(_) => client.refuse(seq, PulseError::NoEntity),
		Command::SetSinkVolume(params) => {
			server.sink_volume = cvolume_to_linear(&params.volume, server.channels());
			client.ack(seq)
		},
		Command::SetSinkMute(params) => {
			server.sink_muted = params.mute;
			client.ack(seq)
		},

		// The microphone's source. A lookup without name and index is the default.
		Command::GetSourceInfo(params) => {
			let source = server
				.source()
				.filter(|_| record::selects_source(params.index, params.name.as_ref()));
			reply_or_no_entity(client, seq, source.as_ref())
		},
		Command::GetSourceInfoList => {
			let sources: pulse::SourceInfoList = server.source().into_iter().collect();
			client.reply(seq, &sources)
		},
		Command::LookupSource(name) => {
			let index = server
				.source()
				.filter(|_| record::selects_source(None, Some(&name)))
				.map(|_| pulse::LookupReply(record::SOURCE_INDEX));
			reply_or_no_entity(client, seq, index.as_ref())
		},
		Command::SetSourceVolume(params) => {
			server.source_volume = cvolume_to_linear(&params.volume, 1)[0];
			client.ack(seq)
		},
		Command::SetSourceMute(params) => {
			server.source_muted = params.mute;
			client.ack(seq)
		},
		Command::SetDefaultSource(_) | Command::SuspendSource(_) => client.ack(seq),

		Command::CreatePlaybackStream(params) => create_playback_stream(client, server, seq, params),
		Command::CreateRecordStream(params) => create_record_stream(client, server, seq, params),
		command => handle_playback_command(client, server, seq, command),
	}
}

fn reply_or_no_entity<T: pulse::CommandReply + std::fmt::Debug>(
	client: &mut Client,
	seq: u32,
	reply: Option<&T>,
) -> Result<(), Error> {
	match reply {
		Some(reply) => client.reply(seq, reply),
		None => client.refuse(seq, PulseError::NoEntity),
	}
}

/// Commands about a playback stream the client created.
fn handle_playback_command(client: &mut Client, server: &ServerState, seq: u32, command: Command) -> Result<(), Error> {
	match command {
		Command::DeletePlaybackStream(channel) => {
			// Like PulseAudio's playback_stream_unlink: a pending drain is
			// answered with an error, never left without a reply.
			let stream = client.playback_streams.remove(&channel);
			for tag in stream.map(|stream| stream.drains).unwrap_or_default() {
				client.refuse(tag, PulseError::NoEntity)?;
			}
		},
		Command::DrainPlaybackStream(channel) => {
			// Mirrors PulseAudio: acknowledged at once when nothing is left to
			// play, otherwise by the clock once the buffer has played out (a
			// corked stream waits for its uncork). See `PlaybackStream::drains`.
			let Some(stream) = client.playback_streams.get_mut(&channel) else {
				return client.refuse(seq, PulseError::NoEntity);
			};
			if stream.buffer.available_frames() != 0 || !stream.drains.is_empty() {
				stream.drains.push(seq);
				stream.trigger();
				return Ok(());
			}
		},
		Command::CorkPlaybackStream(params) => {
			if let Some(stream) = client.playback_streams.get_mut(&params.channel) {
				if params.cork {
					stream.cork();
				} else if let Some(length) = stream.uncork() {
					write_request_message(&mut client.outgoing, params.channel, length, client.protocol_version)?;
				}
			}
		},
		Command::FlushPlaybackStream(channel) => {
			// Mirrors `pa_memblockq_flush_write(bq, false)`: the dropped bytes
			// become demand, requested on the next clock tick.
			if let Some(stream) = client.playback_streams.get_mut(&channel) {
				stream.discard_buffered();
				stream.played_bytes = 0;
				stream.restart();
			}
		},
		Command::TriggerPlaybackStream(channel) => {
			if let Some(stream) = client.playback_streams.get_mut(&channel) {
				stream.trigger();
			}
		},
		Command::PrebufPlaybackStream(channel) => {
			if let Some(stream) = client.playback_streams.get_mut(&channel)
				&& stream.state == StreamState::Playing
			{
				stream.prebuf_force();
			}
		},
		Command::GetPlaybackLatency(params) => {
			let latency = client
				.playback_streams
				.get(&params.channel)
				.map(|stream| pulse::PlaybackLatency {
					sink_usec: SINK_LATENCY_US,
					source_usec: 0,
					playing: stream.state == StreamState::Playing,
					local_time: params.now,
					remote_time: SystemTime::now(),
					write_offset: stream.write_offset as i64,
					read_offset: stream.read_offset as i64,
					underrun_for: u64::MAX,
					playing_for: stream.played_bytes,
				});
			return reply_or_no_entity(client, seq, latency.as_ref());
		},
		Command::SetPlaybackStreamBufferAttr(params) => {
			let mut started = false;
			let reply = client.playback_streams.get_mut(&params.index).map(|stream| {
				started = stream.set_buffer_attr(params.buffer_attr);
				pulse::SetPlaybackStreamBufferAttrReply {
					buffer_attr: stream.buffer_attr,
					configured_sink_latency: SINK_LATENCY_US,
				}
			});
			reply_or_no_entity(client, seq, reply.as_ref())?;
			if started {
				let started = Command::Started(params.index);
				let outgoing = &mut ClientWriter(&mut client.outgoing);
				pulse::write_command_message(outgoing, u32::MAX, &started, client.protocol_version)?;
			}
			return Ok(());
		},
		Command::GetSinkInputInfo(index) => {
			let info = client
				.playback_streams
				.values()
				.find(|stream| stream.stream_index == index)
				.map(|stream| sink_input_info(stream, client.id));
			return reply_or_no_entity(client, seq, info.as_ref());
		},
		Command::GetSinkInputInfoList => {
			let list: pulse::SinkInputInfoList = client
				.playback_streams
				.values()
				.map(|stream| sink_input_info(stream, client.id))
				.collect();
			return client.reply(seq, &list);
		},
		Command::SetSinkInputVolume(params) => {
			for stream in client.playback_streams.values_mut() {
				if stream.stream_index == params.index {
					stream.volume = cvolume_to_linear(&params.volume, server.channels());
				}
			}
		},
		Command::SetSinkInputMute(params) => {
			for stream in client.playback_streams.values_mut() {
				if stream.stream_index == params.index {
					stream.muted = params.mute;
				}
			}
		},
		command => return handle_record_command(client, seq, command),
	}
	client.ack(seq)
}

/// Commands about a record stream the client created.
fn handle_record_command(client: &mut Client, seq: u32, command: Command) -> Result<(), Error> {
	match command {
		Command::DeleteRecordStream(channel) => {
			client.record_streams.remove(&channel);
		},
		Command::CorkRecordStream(params) => {
			if let Some(stream) = client.record_streams.get_mut(&params.channel) {
				stream.corked = params.cork;
			}
		},
		Command::FlushRecordStream(channel) => {
			if let Some(stream) = client.record_streams.get_mut(&channel) {
				stream.flush();
			}
		},
		Command::GetRecordLatency(params) => {
			let latency = client
				.record_streams
				.get(&params.channel)
				.map(|stream| pulse::RecordLatency {
					sink_usec: 0,
					source_usec: 0,
					playing: !stream.corked,
					local_time: params.now,
					remote_time: SystemTime::now(),
					write_offset: (stream.sent + stream.pending_bytes() as u64) as i64,
					read_offset: stream.sent as i64,
				});
			return reply_or_no_entity(client, seq, latency.as_ref());
		},
		Command::SetRecordStreamBufferAttr(params) => {
			let reply = client.record_streams.get_mut(&params.index).map(|stream| {
				stream.buffer_attr = params.buffer_attr;
				record::configure_record_buffer(&mut stream.buffer_attr, &stream.spec);
				pulse::SetRecordStreamBufferAttrReply {
					buffer_attr: stream.buffer_attr,
					configured_source_latency: 0,
				}
			});
			return reply_or_no_entity(client, seq, reply.as_ref());
		},
		Command::GetSourceOutputInfo(index) => {
			let info = client
				.record_streams
				.values()
				.find(|stream| stream.stream_index == index)
				.map(|stream| stream.source_output_info(client.id));
			return reply_or_no_entity(client, seq, info.as_ref());
		},
		Command::GetSourceOutputInfoList => {
			let list: pulse::SourceOutputInfoList = client
				.record_streams
				.values()
				.map(|stream| stream.source_output_info(client.id))
				.collect();
			return client.reply(seq, &list);
		},
		Command::SetSourceOutputVolume(params) => {
			for stream in client.record_streams.values_mut() {
				if stream.stream_index == params.index {
					stream.volume = cvolume_to_linear(&params.volume, 1)[0];
				}
			}
		},
		Command::SetSourceOutputMute(params) => {
			for stream in client.record_streams.values_mut() {
				if stream.stream_index == params.index {
					stream.muted = params.mute;
				}
			}
		},
		Command::UpdatePlaybackStreamProplist(_)
		| Command::SetRecordStreamName(_)
		| Command::UpdateRecordStreamProplist(_)
		| Command::RemoveRecordStreamProplist(_) => {},
		command => {
			tracing::warn!("ignoring command {:?}", command.tag());
			return client.refuse(seq, PulseError::NotImplemented);
		},
	}
	client.ack(seq)
}

/// The most streams of all clients. PulseAudio allows as many for each device.
const MAX_STREAMS: usize = 256;

fn has_all_streams(client: &Client, server: &ServerState) -> bool {
	let full = client.shares().streams + server.others.streams >= MAX_STREAMS;
	if full {
		tracing::warn!("Refusing a stream: there are {MAX_STREAMS} already");
	}
	full
}

/// The sample spec a stream asks for, or the first usable one of its formats.
/// The flag says whether it came from the formats.
fn requested_spec(spec: pulse::SampleSpec, formats: &[pulse::FormatInfo]) -> (pulse::SampleSpec, bool) {
	if spec.format != pulse::SampleFormat::Invalid {
		return (spec, false);
	}
	let parse = |format| {
		sample_spec_from_format(format)
			.inspect_err(|e| tracing::warn!("rejecting invalid format: {e:#}"))
			.ok()
	};
	match formats.iter().find_map(parse) {
		Some(spec) => (spec, true),
		None => (spec, false),
	}
}

fn create_playback_stream(
	client: &mut Client,
	server: &mut ServerState,
	seq: u32,
	params: pulse::PlaybackStreamParams,
) -> Result<(), Error> {
	if has_all_streams(client, server) {
		return client.refuse(seq, PulseError::TooLarge);
	}
	let flags = params.flags;
	let (mut spec, from_formats) = requested_spec(params.sample_spec, &params.formats);
	if !is_supported_format(spec.format) {
		tracing::warn!("rejecting unsupported sample format {:?}", spec.format);
		return client.refuse(seq, PulseError::NotSupported);
	}
	// When fix_channels is set, the client expects the stream to be fixed
	// to the sink's channel configuration (used by winepulse for probing).
	let mut channel_map = params.channel_map;
	if flags.fix_channels {
		spec.channels = server.channels();
		channel_map = server.sink.channel_map;
	}
	// Validate the effective spec (after format/fix_channels fallbacks,
	// which Wine relies on) before any arithmetic or allocation uses it.
	// Like PulseAudio, the channel map must match an explicit spec.
	let explicit_map = (!flags.fix_channels && !from_formats).then_some(&channel_map);
	if let Err(reason) = validate_sample_spec(&spec, explicit_map) {
		tracing::warn!("rejecting playback stream: {reason}");
		return client.refuse(seq, PulseError::Invalid);
	}
	let buffer = match DynPlaybackBuffer::new(spec, channel_map, server.capture_spec) {
		Ok(buffer) => buffer,
		Err(reason) => {
			tracing::warn!("rejecting playback stream: {reason}");
			return client.refuse(seq, PulseError::NotSupported);
		},
	};

	let mut buffer_attr = params.buffer_attr;
	configure_buffer(&mut buffer_attr, &spec);
	let cvolume = params
		.cvolume
		.unwrap_or_else(|| pulse::ChannelVolume::norm(spec.channels));
	let stream_index = server.take_stream_index();
	let mut stream = PlaybackStream {
		stream_index,
		state: if buffer_attr.pre_buffering == 0 || flags.start_corked {
			StreamState::Corked
		} else {
			StreamState::Prebuffering(buffer_attr.pre_buffering as u64)
		},
		buffer_attr,
		buffer,
		volume: cvolume_to_linear(&cvolume, server.channels()),
		muted: flags.start_muted == Some(true),
		// Mirrors pa_memblockq_set_tlength: seed missing = tlength so the first
		// request immediately asks for a full buffer-fill.
		missing: i64::from(buffer_attr.target_length),
		requested: 0,
		played_bytes: 0,
		write_offset: 0,
		read_offset: 0,
		drains: Vec::new(),
		underrun: false,
	};
	// The reply carries the first request, mirroring PA's playback_stream_new()
	// → pop_missing() call.
	let requested_bytes = stream.take_request(false).unwrap_or(0);
	let channel = server.next_playback_channel_index;
	server.next_playback_channel_index += 1;
	client.playback_streams.insert(channel, stream);

	let reply = pulse::CreatePlaybackStreamReply {
		channel,
		stream_index,
		sample_spec: spec,
		channel_map,
		buffer_attr,
		requested_bytes,
		sink_name: Some(SINK_NAME.to_owned()),
		format: server.default_format_info.clone(),
		stream_latency: SINK_LATENCY_US,
		..Default::default()
	};
	client.reply(seq, &reply)
}

/// A record stream from the microphone source, in the format the client asks
/// for; refused when the microphone is off or another source is named.
fn create_record_stream(
	client: &mut Client,
	server: &mut ServerState,
	seq: u32,
	params: pulse::RecordStreamParams,
) -> Result<(), Error> {
	if has_all_streams(client, server) {
		return client.refuse(seq, PulseError::TooLarge);
	}
	let source = server
		.source()
		.filter(|_| record::selects_source(params.source_index, params.source_name.as_ref()));
	let Some(source) = source else {
		tracing::debug!(
			source = ?params.source_name,
			"Refusing a record stream: the only source is the microphone, when it is on"
		);
		return client.refuse(seq, PulseError::NoEntity);
	};

	let (mut sample_spec, spec_from_formats) = requested_spec(params.sample_spec, &params.formats);
	let mut channel_map = params.channel_map;
	// Flags that leave a property to the source take the source's.
	if params.flags.fix_format {
		sample_spec.format = source.sample_spec.format;
	}
	if params.flags.fix_rate {
		sample_spec.sample_rate = source.sample_spec.sample_rate;
	}
	if params.flags.fix_channels {
		sample_spec.channels = source.sample_spec.channels;
		channel_map = source.channel_map;
	}
	let explicit_map = (!params.flags.fix_channels && !spec_from_formats).then_some(&channel_map);
	if let Err(reason) = validate_sample_spec(&sample_spec, explicit_map) {
		tracing::warn!("rejecting record stream: {reason}");
		return client.refuse(seq, PulseError::Invalid);
	}
	if channel_map.num_channels() != sample_spec.channels {
		channel_map = match sample_spec.channels {
			1 => pulse::ChannelMap::mono(),
			2 => pulse::ChannelMap::stereo(),
			channels => {
				tracing::warn!(channels, "rejecting record stream: no channel map");
				return client.refuse(seq, PulseError::Invalid);
			},
		};
	}

	let mut buffer_attr = params.buffer_attr;
	record::configure_record_buffer(&mut buffer_attr, &sample_spec);
	let stream_index = server.next_stream_index;
	let mut stream = match RecordStream::new(
		stream_index,
		sample_spec,
		channel_map,
		buffer_attr,
		params.flags.start_corked,
		server.tick_frames,
	) {
		Ok(stream) => stream,
		Err(reason) => {
			tracing::warn!("rejecting record stream: {reason}");
			return client.refuse(seq, PulseError::NotSupported);
		},
	};
	stream.muted = params.flags.start_muted == Some(true);
	if let Some(volume) = &params.cvolume {
		stream.volume = cvolume_to_linear(volume, 1)[0];
	}
	server.next_stream_index += 1;
	let channel = server.next_record_channel_index;
	server.next_record_channel_index += 1;
	client.record_streams.insert(channel, stream);
	tracing::debug!(
		?sample_spec,
		fragment = buffer_attr.fragment_size,
		"Microphone record stream created"
	);

	let reply = pulse::CreateRecordStreamReply {
		channel,
		stream_index,
		buffer_attr,
		sample_spec,
		channel_map,
		stream_latency: 0,
		sink_index: record::SOURCE_INDEX,
		sink_name: Some(CString::new(record::SOURCE_NAME).unwrap()),
		suspended: false,
		format: format_info(&sample_spec),
	};
	client.reply(seq, &reply)
}

fn sink_input_info(stream: &PlaybackStream, client_id: u32) -> pulse::SinkInputInfo {
	let sample_spec = stream.buffer.sample_spec();
	pulse::SinkInputInfo {
		index: stream.stream_index,
		name: CString::new(format!("stream-{}", stream.stream_index)).unwrap(),
		client_index: Some(client_id),
		sink_index: SINK_INDEX,
		sample_spec,
		cvolume: linear_to_cvolume(&stream.volume),
		muted: stream.muted,
		corked: matches!(stream.state, StreamState::Corked),
		has_volume: true,
		volume_writable: true,
		..Default::default()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::audio::pulse_server::format::MAX_STREAM_RATE;

	fn spec(format: pulse::SampleFormat, channels: u8, sample_rate: u32) -> pulse::SampleSpec {
		pulse::SampleSpec {
			format,
			channels,
			sample_rate,
		}
	}

	fn stereo() -> pulse::SampleSpec {
		spec(pulse::SampleFormat::S16Le, 2, 48_000)
	}

	fn defaults() -> pulse::stream::BufferAttr {
		pulse::stream::BufferAttr {
			max_length: u32::MAX,
			target_length: u32::MAX,
			pre_buffering: u32::MAX,
			minimum_request_length: u32::MAX,
			fragment_size: u32::MAX,
		}
	}

	fn assert_invariants(attr: &pulse::stream::BufferAttr, spec: &pulse::SampleSpec) {
		let frame = spec.channels as u32 * spec.format.bytes_per_sample() as u32;
		for value in [
			attr.max_length,
			attr.minimum_request_length,
			attr.target_length,
			attr.pre_buffering,
		] {
			assert_eq!(value % frame, 0, "{attr:?} for {spec:?}");
		}
		assert!(attr.minimum_request_length >= frame, "{attr:?}");
		assert!(attr.target_length >= 2 * attr.minimum_request_length, "{attr:?}");
		assert!(attr.target_length <= attr.max_length, "{attr:?}");
		assert!(attr.pre_buffering <= attr.target_length, "{attr:?}");
		let one_second = spec.sample_rate as u64 * frame as u64;
		assert!(
			u64::from(attr.max_length) <= one_second.max(100 * frame as u64),
			"{attr:?}"
		);
		assert!(attr.max_length <= 4 * 1024 * 1024, "{attr:?}");
	}

	#[test]
	fn default_stereo_negotiation_is_unchanged() {
		let mut attr = defaults();
		configure_buffer(&mut attr, &stereo());
		// 10 ms of 48 kHz S16 stereo is 1920 bytes.
		assert_eq!(attr.max_length, 1920 * 20);
		assert_eq!(attr.minimum_request_length, 960);
		assert_eq!(attr.target_length, 1920 * 6);
		assert_eq!(attr.pre_buffering, 1920 * 6);
	}

	#[test]
	fn invalid_specs_are_rejected_before_buffer_arithmetic() {
		for invalid in [
			spec(pulse::SampleFormat::S16Le, 0, 48_000),
			spec(pulse::SampleFormat::S16Le, 33, 48_000),
			spec(pulse::SampleFormat::S16Le, u8::MAX, 48_000),
			spec(pulse::SampleFormat::S16Le, 2, 0),
			spec(pulse::SampleFormat::S16Le, 2, MAX_STREAM_RATE + 1),
			spec(pulse::SampleFormat::S16Le, 2, u32::MAX),
			spec(pulse::SampleFormat::Invalid, 2, 48_000),
			spec(pulse::SampleFormat::Alaw, 2, 48_000),
		] {
			assert!(validate_sample_spec(&invalid, None).is_err(), "{invalid:?}");
		}
		for valid in [
			stereo(),
			spec(pulse::SampleFormat::Float32Le, 1, 8_000),
			spec(pulse::SampleFormat::S24Le, 6, 96_000),
			spec(pulse::SampleFormat::S32Be, 8, 192_000),
			spec(pulse::SampleFormat::U8, 32, MAX_STREAM_RATE),
			spec(pulse::SampleFormat::S16Le, 2, 1),
		] {
			assert!(validate_sample_spec(&valid, None).is_ok(), "{valid:?}");
		}
	}

	#[test]
	fn explicit_channel_maps_must_match_the_spec() {
		let stereo_map = pulse::ChannelMap::stereo();
		assert!(validate_sample_spec(&stereo(), Some(&stereo_map)).is_ok());
		let surround = spec(pulse::SampleFormat::S16Le, 6, 48_000);
		assert!(validate_sample_spec(&surround, Some(&stereo_map)).is_err());
		// Format-derived and fix_channels specs are not checked against the map.
		assert!(validate_sample_spec(&surround, None).is_ok());
	}

	#[test]
	fn extreme_attributes_keep_invariants_without_overflow() {
		let edge = [0, 1, 2, 3, 959, 960, 961, u32::MAX - 2, u32::MAX - 1];
		let specs = [
			stereo(),
			spec(pulse::SampleFormat::U8, 1, 1),
			spec(pulse::SampleFormat::S24Le, 3, 44_100),
			spec(pulse::SampleFormat::S24Le, 7, 11_025),
			spec(pulse::SampleFormat::Float32Le, 32, MAX_STREAM_RATE),
			spec(pulse::SampleFormat::S16Le, 2, 99),
		];
		for spec in specs {
			for max_length in edge.iter().copied().chain([u32::MAX]) {
				for minimum_request_length in edge.iter().copied().chain([u32::MAX]) {
					for target_length in edge.iter().copied().chain([u32::MAX]) {
						for pre_buffering in [0, 1, u32::MAX - 1, u32::MAX] {
							let mut attr = pulse::stream::BufferAttr {
								max_length,
								target_length,
								pre_buffering,
								minimum_request_length,
								fragment_size: u32::MAX,
							};
							configure_buffer(&mut attr, &spec);
							assert_invariants(&attr, &spec);
						}
					}
				}
			}
		}
	}

	#[test]
	fn sdl_mix_buffer_stays_large_enough_to_write() {
		// 16384 frames of f32 stereo at 48 kHz is about 341 ms, past the
		// 200 ms default buffer. SDL waits until a whole mix buffer is writable.
		let spec = spec(pulse::SampleFormat::Float32Le, 2, 48_000);
		let mixlen = 16_384 * 8;
		let mut attr = pulse::stream::BufferAttr {
			max_length: u32::MAX,
			target_length: mixlen * 4,
			pre_buffering: u32::MAX,
			minimum_request_length: mixlen,
			fragment_size: u32::MAX,
		};
		configure_buffer(&mut attr, &spec);
		assert!(attr.minimum_request_length >= mixlen, "{attr:?}");
		assert!(attr.target_length >= mixlen, "{attr:?}");
		assert_invariants(&attr, &spec);
	}

	#[test]
	fn renegotiation_is_idempotent() {
		let mut attr = pulse::stream::BufferAttr {
			max_length: 7777,
			target_length: 3333,
			pre_buffering: 1111,
			minimum_request_length: 1001,
			fragment_size: u32::MAX,
		};
		configure_buffer(&mut attr, &stereo());
		let first = attr;
		configure_buffer(&mut attr, &stereo());
		assert_eq!(attr, first);
	}
}
