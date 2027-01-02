//! Removal of rate-control padding from encoded frames.
//!
//! In CBR mode some encoders pad every frame up to the per-frame bit budget:
//! RADV (verified on an RX 9070 XT) emits H.264 filler data (NAL type 12),
//! HEVC FD_NUT (38) and AV1 OBU_PADDING (15); Intel's VA-API driver (iHD,
//! verified on an Arc B390) appends zero bytes after the last H.264/HEVC NAL
//! unit (Annex B `trailing_zero_8bits`) and after the last AV1 tile inside
//! the tile group OBU. With the stream's one-frame virtual
//! buffer that pads each frame to `bitrate / fps`, so a static desktop was
//! sent at the full negotiated bitrate, plus FEC. Decoders discard padding,
//! so it is removed before packetization; the remaining bytes are unchanged.

use crate::session::stream::video::VideoFormat;

const H264_FILLER_DATA: u8 = 12;
const HEVC_FD_NUT: u8 = 38;
const AV1_OBU_TILE_GROUP: u8 = 4;
const AV1_OBU_FRAME: u8 = 6;
const AV1_OBU_PADDING: u8 = 15;

/// Remove padding NAL units/OBUs from one encoded frame in place; returns the
/// number of bytes removed. Malformed or unknown data is left untouched.
pub(super) fn strip(data: &mut Vec<u8>, format: VideoFormat) -> usize {
	let before = data.len();
	if matches!(format, VideoFormat::H264 | VideoFormat::Hevc) {
		trim_trailing_zeros(data);
	}
	match format {
		VideoFormat::H264 => {
			annex_b_units(data, |header| header & 0x1F != H264_FILLER_DATA);
		},
		VideoFormat::Hevc => {
			annex_b_units(data, |header| (header >> 1) & 0x3F != HEVC_FD_NUT);
		},
		VideoFormat::Av1 => {
			strip_av1(data);
		},
		VideoFormat::PyroWave => {},
	};
	before - data.len()
}

/// Drop the zero bytes after the last NAL unit. A NAL unit never ends in a
/// zero byte (H.264 7.4.1, H.265 7.4.2: a trailing `cabac_zero_word` is
/// followed by 0x03), so they are always `trailing_zero_8bits`. Data without
/// a nonzero byte is left untouched.
fn trim_trailing_zeros(data: &mut Vec<u8>) {
	if let Some(length) = length_without_trailing_zeros(data) {
		data.truncate(length);
	}
}

/// The length of `data` up to its last nonzero byte, if it has one. A frame can
/// end in hundreds of kilobytes of padding, so whole chunks, which compile to
/// vector instructions, are skipped before single bytes are compared.
fn length_without_trailing_zeros(mut data: &[u8]) -> Option<usize> {
	while let Some((rest, chunk)) = data.split_last_chunk::<64>()
		&& chunk.iter().fold(0, |bits, &byte| bits | byte) == 0
	{
		data = rest;
	}
	data.iter().rposition(|&byte| byte != 0).map(|last| last + 1)
}

/// Split an Annex B stream at its start codes and keep the NAL units whose
/// first header byte `keep` accepts. Kept bytes are compacted only after the
/// first removed unit is followed by kept data.
fn annex_b_units(data: &mut Vec<u8>, keep: impl Fn(u8) -> bool) {
	let Some((first_begin, first_header)) = start_code(data, 2) else {
		return;
	};
	let mut write = first_begin;
	let mut begin = first_begin;
	let mut header = first_header;
	let mut removed = false;
	loop {
		// `data[header - 1] == 1`, so the next `00 00 01` cannot end before `header + 2`.
		let next = start_code(data, header.saturating_add(2));
		let end = next.map_or(data.len(), |(next_begin, _)| next_begin);
		if data.get(header).is_none_or(|&byte| header >= end || keep(byte)) {
			if removed {
				data.copy_within(begin..end, write);
				write += end - begin;
			} else {
				write = end;
			}
		} else {
			removed = true;
		}
		let Some((next_begin, next_header)) = next else {
			if removed {
				data.truncate(write);
			}
			return;
		};
		begin = next_begin;
		header = next_header;
	}
}

/// Find the next Annex B start code using SIMD 3-byte substring search.
///
/// Using `memmem` on `[0, 0, 1]` instead of `memchr(1)` avoids ~700 false
/// loop exits per 4K compressed frame on random `0x01` payload bytes.
pub(super) fn start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
	static FINDER: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
		std::sync::LazyLock::new(|| memchr::memmem::Finder::new(&[0, 0, 1]));
	let search_start = from.saturating_sub(2);
	let slice = data.get(search_start..)?;
	let rel = FINDER.find(slice)?;
	let zero_start = search_start + rel;
	let begin = if zero_start > 0 && data[zero_start - 1] == 0 {
		zero_start - 1
	} else {
		zero_start
	};
	Some((begin, zero_start + 3))
}

/// Remove AV1 OBU_PADDING and the zero bytes after the last tile of each
/// tile group (OBU_TILE_GROUP, OBU_FRAME), in place. The last tile's size is
/// implicit and the symbol decoder reads past its end as zeros; its trailing
/// one bit is in the last nonzero byte, so the trimmed tile decodes
/// identically (AV1 8.2.4) and `obu_size` is rewritten in its original
/// length. Requires size fields on every OBU but the last; anything
/// unparseable keeps the rest of the frame.
fn strip_av1(data: &mut Vec<u8>) {
	let (mut read, mut write) = (0, 0);
	while read < data.len() {
		let header = data[read];
		let size_at = read + 1 + usize::from(header & 0x04 != 0);
		let parsed = if header & 0x02 != 0 {
			leb128(data.get(size_at..).unwrap_or_default()).and_then(|(size, length)| {
				let payload = size_at.checked_add(length)?;
				let end = payload.checked_add(usize::try_from(size).ok()?)?;
				(end <= data.len()).then_some((length, payload, end))
			})
		} else {
			None
		};
		let Some((length, payload, end)) = parsed else {
			// No size field (the OBU extends to the end) or a malformed one.
			data.copy_within(read.., write);
			write += data.len() - read;
			break;
		};
		match (header >> 3) & 0x0F {
			AV1_OBU_PADDING => {},
			AV1_OBU_TILE_GROUP | AV1_OBU_FRAME => {
				let kept = length_without_trailing_zeros(&data[payload..end]).unwrap_or(end - payload);
				data.copy_within(read..size_at, write);
				let size_field = write + (size_at - read);
				write_leb128(&mut data[size_field..size_field + length], kept as u64);
				data.copy_within(payload..payload + kept, size_field + length);
				write = size_field + length + kept;
			},
			_ => {
				data.copy_within(read..end, write);
				write += end - read;
			},
		}
		read = end;
	}
	data.truncate(write);
}

/// Encode `value` as LEB128 filling `field` exactly (padded with
/// continuation bytes); `value` fits, being at most the value it replaces.
fn write_leb128(field: &mut [u8], mut value: u64) {
	let last = field.len() - 1;
	for (index, byte) in field.iter_mut().enumerate() {
		*byte = (value & 0x7F) as u8 | if index < last { 0x80 } else { 0 };
		value >>= 7;
	}
}

/// Decode an unsigned LEB128 value of at most 8 bytes: (value, bytes read).
pub(super) fn leb128(data: &[u8]) -> Option<(u64, usize)> {
	let mut value = 0u64;
	for (index, &byte) in data.iter().take(8).enumerate() {
		value |= u64::from(byte & 0x7F) << (7 * index);
		if byte & 0x80 == 0 {
			return Some((value, index + 1));
		}
	}
	None
}

#[cfg(test)]
mod tests {
	use super::*;

	fn stripped(mut data: Vec<u8>, format: VideoFormat) -> (Vec<u8>, usize) {
		let removed = strip(&mut data, format);
		(data, removed)
	}

	#[test]
	fn removes_h264_filler_data_and_keeps_other_units() {
		let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F];
		let slice = [0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x00, 0x03, 0x01];
		let filler = [0, 0, 0, 1, 0x0C, 0xFF, 0xFF, 0xFF, 0x80];
		let stream = [&sps[..], &slice, &filler, &filler].concat();
		let (out, removed) = stripped(stream, VideoFormat::H264);
		assert_eq!(out, [&sps[..], &slice].concat());
		assert_eq!(removed, 2 * filler.len());

		// Filler between slices; units after it keep their start codes.
		let stream = [&slice[..], &filler, &slice].concat();
		assert_eq!(stripped(stream, VideoFormat::H264).0, [&slice[..], &slice].concat());
	}

	#[test]
	fn removes_hevc_fd_nut_only() {
		let vps = [0, 0, 0, 1, 0x40, 0x01, 0x0C];
		let idr = [0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x09];
		let fd = [0, 0, 0, 1, 0x4C, 0x01, 0xFF, 0xFF, 0x80];
		let sei = [0, 0, 0, 1, 0x4E, 0x01, 0x89, 0x80];
		let stream = [&vps[..], &sei, &idr, &fd].concat();
		let (out, removed) = stripped(stream, VideoFormat::Hevc);
		assert_eq!(out, [&vps[..], &sei, &idr].concat());
		assert_eq!(removed, fd.len());
	}

	#[test]
	fn removes_trailing_zero_bytes_after_the_last_nal_unit() {
		let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F];
		// Ends in an escaped cabac_zero_word: the 0x03 stays.
		let slice = [0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x00, 0x03];
		let stream = [&sps[..], &slice, &[0; 1000]].concat();
		let (out, removed) = stripped(stream, VideoFormat::H264);
		assert_eq!(out, [&sps[..], &slice].concat());
		assert_eq!(removed, 1000);

		let idr = [0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x09];
		let fd = [0, 0, 0, 1, 0x4C, 0x01, 0xFF, 0xFF, 0x80];
		let stream = [&idr[..], &fd, &[0; 7]].concat();
		assert_eq!(stripped(stream, VideoFormat::Hevc), (idr.to_vec(), fd.len() + 7));

		// AV1 metadata ending in zero bytes is left alone.
		let obu = vec![0x2A, 0x02, 0xAA, 0x00];
		assert_eq!(stripped(obu.clone(), VideoFormat::Av1), (obu, 0));
		// Only zeros: not a stream.
		assert_eq!(stripped(vec![0; 16], VideoFormat::H264).1, 0);
	}

	#[test]
	fn finds_the_last_nonzero_byte_at_every_chunk_boundary() {
		assert_eq!(length_without_trailing_zeros(&[]), None);
		assert_eq!(length_without_trailing_zeros(&[0; 200]), None);
		for length in 1..200 {
			for zeros in [0, 1, 63, 64, 65, 128, 1000] {
				let mut data = vec![0; length + zeros];
				data[length - 1] = 1;
				assert_eq!(length_without_trailing_zeros(&data), Some(length), "{zeros} zeros");
			}
		}
	}

	#[test]
	fn leaves_streams_without_padding_unchanged() {
		let stream = vec![0, 0, 0, 1, 0x65, 0x88, 0, 0, 3, 1, 0, 0, 1, 0x41, 0x9A];
		assert_eq!(stripped(stream.clone(), VideoFormat::H264), (stream.clone(), 0));
		// Not Annex B at all.
		assert_eq!(stripped(vec![0x0C, 0xFF, 1], VideoFormat::H264).1, 0);
		assert_eq!(stripped(stream.clone(), VideoFormat::PyroWave), (stream, 0));
	}

	#[test]
	fn annex_b_boundary_cases_preserve_non_filler_bytes() {
		let three_byte = [0, 0, 1, 0x65, 0xAA];
		let four_byte = [0, 0, 0, 1, 0x67, 0xBB];
		let filler = [0, 0, 1, 0x0C, 0xFF];
		let stream = [&three_byte[..], &filler, &four_byte].concat();
		assert_eq!(
			stripped(stream, VideoFormat::H264).0,
			[&three_byte[..], &four_byte].concat()
		);

		// Prefix bytes before the first start code remain byte-for-byte intact.
		let leading = [0x99, 0x88, 0, 0, 1, 0x65, 0xAA];
		assert_eq!(stripped(leading.to_vec(), VideoFormat::H264).0, leading);

		// 00 00 03 01 is an escaped payload sequence, not a start code.
		let escaped = [0, 0, 1, 0x65, 0x11, 0, 0, 3, 1, 0x22];
		assert_eq!(stripped(escaped.to_vec(), VideoFormat::H264), (escaped.to_vec(), 0));

		// An empty unit between adjacent start codes is malformed and retained.
		let malformed = [0, 0, 1, 0x65, 0xAA, 0, 0, 1, 0, 0, 1];
		assert_eq!(stripped(malformed.to_vec(), VideoFormat::H264), (malformed.to_vec(), 0));

		// Single-byte filler NAL immediately followed by the next start code.
		let tiny_filler = [0, 0, 1, 0x0C, 0, 0, 1, 0x65, 0xAA];
		assert_eq!(
			stripped(tiny_filler.to_vec(), VideoFormat::H264),
			(vec![0, 0, 1, 0x65, 0xAA], 4)
		);

		// A payload 0x01 byte immediately before a start code must still find the start code.
		let one_before_start = [0, 0, 1, 0x01, 0, 0, 1, 0x0C, 0xFF];
		assert_eq!(
			stripped(one_before_start.to_vec(), VideoFormat::H264),
			(vec![0, 0, 1, 0x01], 5)
		);
	}

	#[test]
	fn annex_b_trailing_and_middle_fillers_compact_correctly() {
		let slice_a = [0, 0, 1, 0x65, 0xAA, 0xBB];
		let slice_b = [0, 0, 0, 1, 0x41, 0xCC];
		let filler_a = [0, 0, 1, 0x0C, 0xFF];
		let filler_b = [0, 0, 0, 1, 0x0C, 0xFE];
		let trailing = [&slice_a[..], &filler_a, &filler_b].concat();
		assert_eq!(
			stripped(trailing, VideoFormat::H264),
			(slice_a.to_vec(), filler_a.len() + filler_b.len())
		);

		let middle_and_trailing = [&slice_a[..], &filler_a, &slice_b, &filler_b].concat();
		assert_eq!(
			stripped(middle_and_trailing, VideoFormat::H264),
			([&slice_a[..], &slice_b].concat(), filler_a.len() + filler_b.len())
		);
	}

	#[test]
	fn annex_b_short_and_large_buffers_are_safe() {
		for data in [vec![], vec![1], vec![0, 0], vec![0, 0, 1]] {
			let expected = data.clone();
			assert_eq!(stripped(data, VideoFormat::H264), (expected, 0));
		}

		let mut large = vec![0, 0, 1, 0x65];
		large.resize(64 * 1024, 0x55);
		let expected = large.clone();
		assert_eq!(stripped(large, VideoFormat::H264), (expected, 0));
	}

	#[test]
	fn removes_av1_padding_obus() {
		let temporal_delimiter = [0x12, 0x00];
		let frame = [0x32, 0x03, 0xAA, 0xBB, 0xCC];
		// OBU_PADDING with a two-byte LEB128 size (130 bytes).
		let padding: Vec<u8> = [0x7A, 0x82, 0x01].into_iter().chain([0xFF; 130]).collect();
		// Extension header present.
		let padding_ext = [0x7E, 0x00, 0x01, 0xFF];
		let stream = [&temporal_delimiter[..], &frame, &padding, &padding_ext].concat();
		let (out, removed) = stripped(stream, VideoFormat::Av1);
		assert_eq!(out, [&temporal_delimiter[..], &frame].concat());
		assert_eq!(removed, padding.len() + padding_ext.len());
	}

	#[test]
	fn trims_zero_padding_after_the_last_av1_tile_and_keeps_the_size_length() {
		let temporal_delimiter = [0x12, 0x00];
		let frame_header = [0x1A, 0x02, 0x10, 0x80];
		// OBU_TILE_GROUP with a four-byte size of 6: data, then 3 zero bytes.
		let tile_group = [0x22, 0x86, 0x80, 0x80, 0x00, 0xAB, 0x00, 0x01, 0x00, 0x00, 0x00];
		let stream = [&temporal_delimiter[..], &frame_header, &tile_group].concat();
		let (out, removed) = stripped(stream, VideoFormat::Av1);
		assert_eq!(removed, 3);
		let trimmed = [0x22, 0x83, 0x80, 0x80, 0x00, 0xAB, 0x00, 0x01];
		assert_eq!(out, [&temporal_delimiter[..], &frame_header, &trimmed].concat());

		// OBU_FRAME (header and tile) followed by padding, then a second
		// temporal unit's frame: both trimmed, the padding removed.
		let frame = [0x32, 0x04, 0x10, 0x55, 0x00, 0x00];
		let padding = [0x7A, 0x01, 0xFF];
		let stream = [&frame[..], &padding, &frame].concat();
		let (out, removed) = stripped(stream, VideoFormat::Av1);
		assert_eq!(out, [0x32, 0x02, 0x10, 0x55, 0x32, 0x02, 0x10, 0x55]);
		assert_eq!(removed, 2 + padding.len() + 2);
	}

	#[test]
	fn av1_keeps_everything_after_an_unparseable_obu() {
		let padding = [0x7A, 0x01, 0xFF];
		// Truncated size: claims 9 bytes, has 2.
		let truncated = [0x32, 0x09, 0xAA, 0xBB];
		let stream = [&padding[..], &truncated, &padding].concat();
		let (out, removed) = stripped(stream, VideoFormat::Av1);
		assert_eq!(out, [&truncated[..], &padding].concat());
		assert_eq!(removed, padding.len());
	}
}
