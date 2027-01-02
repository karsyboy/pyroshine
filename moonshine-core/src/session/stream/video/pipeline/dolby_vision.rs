//! Frame-local CM v2.9 metadata for the HEVC Dolby Vision path.

use dolby_vision::rpu::{
	dovi_rpu::DoviRpu,
	extension_metadata::blocks::{ExtMetadataBlock, ExtMetadataBlockLevel1, ExtMetadataBlockLevel6},
	generate::GenerateConfig,
	vdr_dm_data::CmVersion,
};

use super::convert::{LuminanceSample, pq_code};
use super::padding::start_code;
use crate::session::capture::frame::Hdr10Metadata;
use crate::session::stream::video::DolbyVisionProfile;

#[derive(Debug, thiserror::Error)]
#[error("could not write profile 8 RPU: {0}")]
pub(super) struct RpuError(String);

#[derive(Default)]
pub(super) struct RpuWriter {
	template: Option<((DolbyVisionProfile, Hdr10Metadata), DoviRpu)>,
	previous: Option<((u16, u16, u16), bool)>,
	nal: Vec<u8>,
}

impl RpuWriter {
	pub(super) fn write(
		&mut self,
		access_unit: &mut Vec<u8>,
		sample: &LuminanceSample,
		profile: DolbyVisionProfile,
		metadata: Hdr10Metadata,
		key_frame: bool,
	) -> Result<bool, RpuError> {
		if !accepts_rpu(access_unit) {
			return Ok(false);
		}
		let key = (profile, metadata);
		if self.template.as_ref().is_none_or(|(last, _)| *last != key) {
			self.template = Some((key, template(profile, metadata)?));
			self.previous = None;
		}
		let levels = sample.dolby_level1();
		// Treat each random access point as independent. Between them an abrupt
		// change of over 1/32 in mean PQ or 1/16 in peak PQ marks a scene refresh.
		let refresh = key_frame
			|| self
				.previous
				.is_none_or(|((_, peak, mean), _)| levels.1.abs_diff(peak) > 256 || levels.2.abs_diff(mean) > 128);
		if self.previous != Some((levels, refresh)) {
			let (_, rpu) = self.template.as_mut().expect("profile 8 template");
			let dm = rpu.vdr_dm_data.as_mut().expect("profile 8 display metadata");
			let block = ExtMetadataBlockLevel1::from_stats_cm_version(levels.0, levels.1, levels.2, CmVersion::V29);
			*dm.get_block_mut(1).expect("profile 8 level 1") = ExtMetadataBlock::Level1(block);
			dm.set_scene_cut(refresh);
			self.nal = rpu
				.write_hevc_unspec62_nalu()
				.map_err(|error| RpuError(error.to_string()))?;
			self.previous = Some((levels, refresh));
		}
		access_unit.extend_from_slice(&[0, 0, 0, 1]);
		access_unit.extend_from_slice(&self.nal);
		Ok(true)
	}

	/// A gap discards comparisons against the previous native HDR picture.
	pub(super) fn clear_scene(&mut self) {
		self.previous = None;
	}
}

fn template(profile: DolbyVisionProfile, metadata: Hdr10Metadata) -> Result<DoviRpu, RpuError> {
	let max_nits = metadata.mastering.max_luminance as f32 / 10_000.0;
	let min_nits = metadata.mastering.min_luminance as f32 / 10_000.0;
	let config = GenerateConfig {
		cm_version: CmVersion::V29,
		source_min_pq: Some(pq_code(min_nits)),
		source_max_pq: Some(pq_code(max_nits)),
		level6: Some(ExtMetadataBlockLevel6 {
			max_display_mastering_luminance: max_nits.min(10_000.0).round() as u16,
			min_display_mastering_luminance: metadata.mastering.min_luminance.min(10_000) as u16,
			max_content_light_level: metadata.max_cll.min(10_000),
			max_frame_average_light_level: metadata.max_fall.min(10_000),
		}),
		default_metadata_blocks: vec![ExtMetadataBlock::Level1(ExtMetadataBlockLevel1::default())],
		..Default::default()
	};
	// Profile 8.4 uses the crate's HLG-to-PQ polynomial/MMR reshaping.
	// The HLG base picture is unchanged for a conventional HEVC decoder.
	match profile {
		DolbyVisionProfile::Pq => DoviRpu::profile81_config(&config),
		DolbyVisionProfile::Hlg => DoviRpu::profile84_config(&config),
	}
	.map_err(|error| RpuError(error.to_string()))
}

fn accepts_rpu(access_unit: &[u8]) -> bool {
	let mut has_base_picture = false;
	let mut from = 0;
	while let Some((_, header)) = start_code(access_unit, from) {
		let Some(nal) = access_unit.get(header..header + 2) else {
			return false;
		};
		let (kind, layer) = ((nal[0] >> 1) & 63, (nal[0] & 1) << 5 | nal[1] >> 3);
		if layer != 0 || kind >= 62 {
			return false;
		}
		has_base_picture |= kind <= 31;
		from = header + 2;
	}
	has_base_picture
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn profile81_is_frame_local_and_keeps_the_base_unchanged() {
		const IDR: &[u8] = &[0, 0, 0, 1, 0x26, 1, 0x80];
		let metadata = Hdr10Metadata::for_stream(None);
		let mut writer = RpuWriter::default();
		let mut previous_peak = 0;
		for (nits, random_access, refresh) in [
			(400.0, true, true),
			(400.0, false, false),
			(1500.0, false, true),
			(1500.0, true, true),
		] {
			let mut au = IDR.to_vec();
			let sample = LuminanceSample::test_sample(nits);
			assert!(
				writer
					.write(&mut au, &sample, DolbyVisionProfile::Pq, metadata, random_access)
					.unwrap()
			);
			assert_eq!(&au[..IDR.len()], IDR);
			let rpu = DoviRpu::parse_unspec62_nalu(&au[IDR.len() + 4..]).unwrap();
			assert_eq!(rpu.dovi_profile, 8);
			assert!(!rpu.header.use_prev_vdr_rpu_flag);
			let dm = rpu.vdr_dm_data.as_ref().unwrap();
			assert_eq!(dm.scene_refresh_flag != 0, refresh);
			let Some(ExtMetadataBlock::Level1(block)) = dm.get_block(1) else {
				panic!("missing level 1");
			};
			assert!(block.max_pq >= previous_peak);
			assert_eq!(block.max_pq, pq_code(nits));
			previous_peak = block.max_pq;
			assert!(
				!writer
					.write(&mut au, &sample, DolbyVisionProfile::Pq, metadata, false)
					.unwrap()
			);
		}
		writer.clear_scene();
		let mut au = IDR.to_vec();
		assert!(
			writer
				.write(
					&mut au,
					&LuminanceSample::test_sample(400.0),
					DolbyVisionProfile::Pq,
					metadata,
					false
				)
				.unwrap()
		);
		let rpu = DoviRpu::parse_unspec62_nalu(&au[IDR.len() + 4..]).unwrap();
		assert_eq!(rpu.vdr_dm_data.unwrap().scene_refresh_flag, 1);
	}

	#[test]
	fn dolby_vision_profile_change_updates_the_reshaping_and_refreshes_the_scene() {
		use dolby_vision::rpu::rpu_data_mapping::DoviMappingMethod::{MMR, Polynomial};
		let idr = [0, 0, 0, 1, 0x26, 1, 0x80];
		let mut writer = RpuWriter::default();
		let sample = LuminanceSample::test_sample(400.0);
		for profile in [DolbyVisionProfile::Pq, DolbyVisionProfile::Hlg, DolbyVisionProfile::Pq] {
			let mut au = idr.to_vec();
			assert!(
				writer
					.write(&mut au, &sample, profile, Hdr10Metadata::for_stream(None), false)
					.unwrap()
			);
			assert_eq!(&au[..idr.len()], &idr);
			let rpu = DoviRpu::parse_unspec62_nalu(&au[idr.len() + 4..]).unwrap();
			let curves = rpu.rpu_data_mapping.unwrap().curves;
			let chroma = if profile == DolbyVisionProfile::Hlg {
				MMR
			} else {
				Polynomial
			};
			assert_eq!(curves.map(|curve| curve.mapping_idc), [Polynomial, chroma, chroma]);
			assert_eq!(rpu.vdr_dm_data.unwrap().scene_refresh_flag, 1);
		}
	}

	#[test]
	fn does_not_write_to_parameter_sets_or_a_second_layer() {
		let mut writer = RpuWriter::default();
		let sample = LuminanceSample::test_sample(500.0);
		for data in [&[0, 0, 1, 0x40, 1, 0x80][..], &[0, 0, 1, 0x26, 9, 0x80][..]] {
			let mut au = data.to_vec();
			assert!(
				!writer
					.write(
						&mut au,
						&sample,
						DolbyVisionProfile::Hlg,
						Hdr10Metadata::for_stream(None),
						true
					)
					.unwrap()
			);
			assert_eq!(au, data);
		}
	}
}
