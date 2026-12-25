//! Single-window SMPTE ST 2094-40 Application 4, version 1 (Profile A).

use super::super::{convert::LuminanceSample, padding::start_code};
use super::escape_rbsp;

const REGISTRATION: [u8; 6] = [0xb5, 0x00, 0x3c, 0x00, 0x01, 0x04];
const USER_DATA_REGISTERED: u8 = 4;
const PREFIX_SEI: u8 = 39;
const PAYLOAD_LEN: usize = REGISTRATION.len() + 339_usize.div_ceil(8);

fn payload(sample: &LuminanceSample) -> [u8; PAYLOAD_LEN] {
	let mut bytes = [0; PAYLOAD_LEN];
	bytes[..REGISTRATION.len()].copy_from_slice(&REGISTRATION);
	let mut offset = REGISTRATION.len() * 8;
	let mut write = |width: usize, value: u32| {
		debug_assert!(value < (1 << width));
		for bit in (0..width).rev() {
			bytes[offset / 8] |= (((value >> bit) & 1) as u8) << (7 - offset % 8);
			offset += 1;
		}
	};
	// MaxSCL, average MaxRGB and the distribution use 0.1 cd/m² units
	// (100000 represents the ST 2084 reference peak of 10000 cd/m²).
	let units = |nits: f32| (nits.clamp(0.0, 10_000.0) * 10.0).round() as u32;
	write(8, 1); // application_version
	write(2, 1); // num_windows (the full picture)
	write(27, 0); // targeted display luminance (Profile A)
	write(1, 0); // targeted display actual peak luminance flag
	for peak in sample.channel_peaks {
		write(17, units(peak));
	}
	write(17, units(sample.average_maxrgb_nits));
	write(4, 9);
	for percentile in [1, 5, 10, 25, 50, 75, 90, 95, 99] {
		write(7, percentile);
		// Version 1 reserves these two distribution entries (ST 2094-40 §8.5.4).
		write(
			17,
			match percentile {
				5 => 0,
				10 => 255,
				_ => units(sample.maxrgb_percentile_nits(percentile)),
			},
		);
	}
	write(10, 0); // fraction_bright_pixels
	write(1, 0); // mastering display actual peak luminance flag
	write(1, 0); // tone mapping flag (receiver derives the curve)
	write(1, 0); // color saturation mapping flag
	debug_assert_eq!(offset, REGISTRATION.len() * 8 + 339);
	bytes
}

/// Insert one prefix SEI before the first VCL NAL of an Annex B access unit.
/// Preserve any HDR10+ already registered there, including in a combined SEI.
pub(in crate::session::stream::video::pipeline) fn inject_hdr10_plus(
	data: &mut Vec<u8>,
	sample: &LuminanceSample,
) -> bool {
	let mut next = start_code(data, 2);
	while let Some((begin, header)) = next {
		let Some(nal) = data.get(header..).filter(|nal| nal.len() >= 3) else {
			return false;
		};
		match (nal[0] >> 1) & 0x3f {
			0..=31 => {
				let payload = payload(sample);
				let rbsp = [USER_DATA_REGISTERED, PAYLOAD_LEN as u8]
					.into_iter()
					.chain(payload)
					.chain([0x80]);
				// Worst case is one added escape byte for every two input bytes.
				let mut sei = [0; 6 + (PAYLOAD_LEN + 3) * 3 / 2];
				sei[..6].copy_from_slice(&[0, 0, 0, 1, PREFIX_SEI << 1, nal[1] & 7]);
				let mut len = 6;
				escape_rbsp(rbsp, |byte| {
					sei[len] = byte;
					len += 1;
				});
				let original_len = data.len();
				data.resize(original_len + len, 0);
				data.copy_within(begin..original_len, begin + len);
				data[begin..begin + len].copy_from_slice(&sei[..len]);
				return true;
			},
			kind => {
				next = start_code(data, header + 2);
				let end = next.map_or(data.len(), |(begin, _)| begin);
				if kind == PREFIX_SEI && data.get(header + 2..end).is_some_and(has_registration) {
					return false;
				}
			},
		}
	}
	false
}

fn has_registration(ebsp: &[u8]) -> bool {
	let mut zeros = 0;
	let mut rbsp = ebsp.iter().copied().filter(|&byte| {
		if zeros == 2 && byte == 3 {
			zeros = 0;
			false
		} else {
			zeros = if byte == 0 { zeros + 1 } else { 0 };
			true
		}
	});
	let extended = |rbsp: &mut dyn Iterator<Item = u8>| {
		let mut total = 0usize;
		loop {
			let byte = rbsp.next()?;
			total = total.checked_add(usize::from(byte))?;
			if byte != 255 {
				return Some(total);
			}
		}
	};
	while let (Some(kind), Some(size)) = (extended(&mut rbsp), extended(&mut rbsp)) {
		let mut message = rbsp.by_ref().take(size);
		if kind == usize::from(USER_DATA_REGISTERED)
			&& size > REGISTRATION.len()
			&& message.by_ref().take(REGISTRATION.len()).eq(REGISTRATION)
			&& message.next().is_some()
		{
			return true;
		}
		message.for_each(drop);
	}
	false
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn hdr10_plus_insertion_is_idempotent_and_preserves_static_metadata_and_order() {
		let sample = LuminanceSample::test_sample(1000.0);
		let vps = [0, 0, 0, 1, 0x40, 1, 0x80];
		let static_sei = super::super::build_sei_nal(137, &[0; 24], true);
		let clli = super::super::build_sei_nal(144, &[0; 4], true);
		let idr_and_second_slice = [0, 0, 1, 0x26, 1, 0x80, 0, 0, 1, 0x26, 1, 0x81];
		let prefix = [vps.as_slice(), &static_sei, &clli].concat();
		let mut accessory_only = prefix.clone();
		assert!(!inject_hdr10_plus(&mut accessory_only, &sample));
		assert_eq!(accessory_only, prefix);

		let mut idr = [prefix.as_slice(), &idr_and_second_slice].concat();
		assert!(inject_hdr10_plus(&mut idr, &sample));
		assert!(idr.starts_with(&prefix));
		assert!(idr.ends_with(&idr_and_second_slice));
		let sei = &idr[prefix.len()..idr.len() - idr_and_second_slice.len()];
		assert_eq!(&sei[..6], &[0, 0, 0, 1, 0x4e, 1]);
		assert!(sei[6..].windows(3).any(|bytes| bytes == [0, 0, 3]));
		assert!(has_registration(&sei[6..]));
		assert_eq!(start_code(sei, 6), None);
		let once = idr.clone();
		assert!(!inject_hdr10_plus(&mut idr, &sample));
		assert_eq!(idr, once);
	}

	#[test]
	fn hdr10_plus_registration_can_follow_other_messages_in_a_prefix_sei() {
		let sample = LuminanceSample::test_sample(1000.0);
		let mut data = vec![0, 0, 1, PREFIX_SEI << 1, 1];
		let rbsp = [255, 1, 255, 0]
			.into_iter()
			.chain(std::iter::repeat_n(0, 255))
			.chain([USER_DATA_REGISTERED, PAYLOAD_LEN as u8])
			.chain(payload(&sample))
			.chain([0x80]);
		escape_rbsp(rbsp, |byte| data.push(byte));
		data.extend([0, 0, 1, 2, 1, 0x80]);
		let original = data.clone();
		inject_hdr10_plus(&mut data, &sample);
		assert_eq!(data, original);
	}
}
