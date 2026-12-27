//! Selection of one dynamic metadata format for an already negotiated video base.

use super::stream::video::{
	BitDepth, ColorRange, NegotiatedVideoFormat, TransferFunction, VideoChromaSampling, VideoCodec,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Caps(u8);

impl Caps {
	pub(crate) const HDR10_PLUS: Self = Self(1);
	pub(crate) const HDR10_PLUS_WITH_DOLBY_VISION81: Self = Self(0x09);
	pub(crate) const DOLBY_VISION84: Self = Self(0x10);

	pub(crate) fn from_wire(bits: u64) -> Self {
		Self((bits & 0x1f) as u8)
	}

	fn contains(self, format: Format) -> bool {
		self.0 & (1 << (format as u8 - 1)) != 0
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Preference {
	#[default]
	Auto,
	DolbyVision,
	Hdr10Plus,
	Base,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Offer {
	pub caps: Option<Caps>,
	pub preference: Preference,
	pub direct_surface: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Format {
	#[default]
	Base = 0,
	Hdr10Plus = 1,
	VividPq = 2,
	VividHlg = 3,
	DolbyVision81 = 4,
	DolbyVision84 = 5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fallback {
	CodecUnsupported,
	ColorspaceUnsupported,
	ClientCapsMissing,
	DirectSurfaceMissing,
	EncoderUnsupported,
	Preference,
}

impl Fallback {
	pub(crate) fn wire(self) -> &'static str {
		match self {
			Self::CodecUnsupported => "codec_unsupported",
			Self::ColorspaceUnsupported => "colorspace_unsupported",
			Self::ClientCapsMissing => "client_caps_missing",
			Self::DirectSurfaceMissing => "direct_surface_missing",
			Self::EncoderUnsupported => "encoder_unsupported",
			Self::Preference => "preference",
		}
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Selection {
	pub format: Format,
	pub fallback: Option<Fallback>,
}

/// A committed extension response. Only the body digest is retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AcceptedAnnounce {
	pub body: [u8; 32],
	pub peer: std::net::IpAddr,
	pub base: NegotiatedVideoFormat,
	pub selection: Selection,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BaseTransfer {
	Sdr,
	Pq,
	Hlg,
}

#[derive(Clone, Copy)]
pub(crate) struct Base {
	codec: VideoCodec,
	chroma: VideoChromaSampling,
	transfer: BaseTransfer,
	range: ColorRange,
	synthetic_hdr: bool,
}

impl From<NegotiatedVideoFormat> for Base {
	fn from(format: NegotiatedVideoFormat) -> Self {
		let transfer = match format.transfer {
			TransferFunction::Pq if format.hdr && format.bit_depth == BitDepth::Ten => BaseTransfer::Pq,
			TransferFunction::Hlg if format.hdr && format.bit_depth == BitDepth::Ten => BaseTransfer::Hlg,
			_ => BaseTransfer::Sdr,
		};
		Self {
			codec: format.codec,
			chroma: format.chroma,
			transfer,
			range: format.range,
			// The synthetic SDR expansion targets PQ. HLG only maps SDR reference white.
			synthetic_hdr: false,
		}
	}
}

impl Base {
	fn eligible(&self, format: Format) -> Result<(), Fallback> {
		use BaseTransfer::{Hlg, Pq};
		use Format::*;

		let (supported_codec, supported_base) = match format {
			Base => return Ok(()),
			Hdr10Plus => (
				matches!(self.codec, VideoCodec::Hevc | VideoCodec::Av1),
				self.transfer == Pq,
			),
			VividPq => (self.codec == VideoCodec::Hevc, self.transfer == Pq),
			VividHlg => (self.codec == VideoCodec::Hevc, self.transfer == Hlg),
			DolbyVision81 | DolbyVision84 => {
				let transfer_matches = match format {
					DolbyVision81 => self.transfer == Pq && !self.synthetic_hdr,
					_ => self.transfer == Hlg && !self.synthetic_hdr,
				};
				(
					self.codec == VideoCodec::Hevc,
					transfer_matches && self.chroma == VideoChromaSampling::Yuv420 && self.range == ColorRange::Limited,
				)
			},
		};
		if !supported_codec {
			return Err(Fallback::CodecUnsupported);
		}
		if !supported_base {
			return Err(Fallback::ColorspaceUnsupported);
		}
		Ok(())
	}
}

impl Offer {
	pub(crate) fn select(self, base: Base, backend: Caps) -> Selection {
		use Format::*;
		let caps = self.caps.unwrap_or_default();
		let offers_dv = caps.contains(DolbyVision81) || caps.contains(DolbyVision84);
		let prefers_dv =
			self.preference == Preference::DolbyVision || (self.preference == Preference::Auto && offers_dv);
		let mut fallback = (!prefers_dv && offers_dv).then_some(Fallback::Preference);
		if self.preference == Preference::Base {
			return Selection { format: Base, fallback };
		}

		let available = |format| {
			base.eligible(format)?;
			if !backend.contains(format) {
				return Err(Fallback::EncoderUnsupported);
			}
			Ok(())
		};
		let dv = || {
			// A joint PQ/HLG report prioritizes the PQ base, as on Foundation.
			let format = if caps.contains(DolbyVision81) {
				DolbyVision81
			} else {
				DolbyVision84
			};
			if !offers_dv {
				return Err(Fallback::ClientCapsMissing);
			}
			base.eligible(format)?;
			if !self.direct_surface {
				return Err(Fallback::DirectSurfaceMissing);
			}
			available(format)?;
			Ok(format)
		};
		if prefers_dv {
			match dv() {
				Ok(format) => return Selection { format, fallback: None },
				Err(reason) => fallback = Some(reason),
			}
		}

		if caps.contains(Hdr10Plus) {
			match available(Hdr10Plus) {
				Ok(()) => {
					return Selection {
						format: Hdr10Plus,
						fallback,
					};
				},
				Err(reason) => {
					fallback.get_or_insert(reason);
				},
			}
		} else if self.preference == Preference::Hdr10Plus {
			fallback.get_or_insert(Fallback::ClientCapsMissing);
		}

		if self.preference == Preference::Auto {
			let vivid = if base.transfer == BaseTransfer::Hlg {
				VividHlg
			} else {
				VividPq
			};
			if caps.contains(vivid) {
				match available(vivid) {
					Ok(()) => {
						return Selection {
							format: vivid,
							fallback,
						};
					},
					Err(reason) => {
						fallback.get_or_insert(reason);
					},
				}
			} else if caps.contains(VividPq) || caps.contains(VividHlg) {
				fallback.get_or_insert(Fallback::ColorspaceUnsupported);
			}
		}
		Selection { format: Base, fallback }
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn selection_matrix_keeps_an_unavailable_backend_on_the_base() {
		use super::super::stream::video::ChromaFormat::{Yuv420, Yuv444};
		use BaseTransfer::{Hlg, Pq, Sdr};
		use Fallback::{
			ClientCapsMissing, CodecUnsupported, ColorspaceUnsupported, DirectSurfaceMissing, EncoderUnsupported,
		};
		use Format::*;
		use Preference::{Auto, DolbyVision, Hdr10Plus as PreferPlus};
		use VideoCodec::{Av1, Hevc};

		let pq = |codec, chroma| super::Base {
			codec,
			chroma,
			transfer: Pq,
			range: ColorRange::Limited,
			synthetic_hdr: false,
		};
		let hevc = || pq(Hevc, Yuv420);
		let hlg = || super::Base {
			transfer: Hlg,
			..hevc()
		};
		let sdr = || super::Base {
			transfer: Sdr,
			..hevc()
		};
		let offer = |bits: Option<u64>, preference, direct_surface| Offer {
			caps: bits.map(Caps::from_wire),
			preference,
			direct_surface,
		};
		let auto = |bits| offer(Some(bits), Auto, false);
		let unsupported = Some(EncoderUnsupported);
		let color = Some(ColorspaceUnsupported);
		let surface = Some(DirectSurfaceMissing);
		let preference = Some(Fallback::Preference);
		let missing = Some(ClientCapsMissing);

		let cases = [
			(Offer::default(), hevc(), Base, None, None),
			(offer(Some(0), Preference::Base, false), hevc(), Base, None, None),
			(auto(1 << 63), hevc(), Base, None, None),
			(auto(1 << 63 | 1), hevc(), Hdr10Plus, None, unsupported),
			(auto(1), hevc(), Hdr10Plus, None, unsupported),
			(auto(1), pq(Av1, Yuv420), Hdr10Plus, None, unsupported),
			(offer(Some(0), Preference::Base, false), hlg(), Base, None, None),
			(offer(Some(9), Auto, true), hevc(), DolbyVision81, None, unsupported),
			(
				offer(Some(16), DolbyVision, true),
				hlg(),
				DolbyVision84,
				None,
				unsupported,
			),
			(
				offer(Some(16), DolbyVision, true),
				super::Base {
					synthetic_hdr: true,
					..hlg()
				},
				Base,
				color,
				color,
			),
			(auto(9), hevc(), Hdr10Plus, surface, surface),
			(
				offer(Some(9), Auto, true),
				pq(Av1, Yuv420),
				Hdr10Plus,
				Some(CodecUnsupported),
				Some(CodecUnsupported),
			),
			(offer(Some(9), Auto, true), pq(Hevc, Yuv444), Hdr10Plus, color, color),
			(
				offer(Some(9), DolbyVision, true),
				NegotiatedVideoFormat::hdr10(Hevc, Yuv444, ColorRange::Full).into(),
				Hdr10Plus,
				color,
				color,
			),
			(
				offer(Some(9), DolbyVision, true),
				NegotiatedVideoFormat::hdr10(Hevc, Yuv420, ColorRange::Full).into(),
				Hdr10Plus,
				color,
				color,
			),
			(auto(1), pq(Hevc, Yuv444), Hdr10Plus, None, unsupported),
			(
				offer(Some(9), Preference::Base, true),
				hevc(),
				Base,
				preference,
				preference,
			),
			(
				offer(Some(9), PreferPlus, true),
				hevc(),
				Hdr10Plus,
				preference,
				preference,
			),
			(auto(2), hevc(), VividPq, None, unsupported),
			(auto(4), hlg(), VividHlg, None, unsupported),
			(auto(4), hevc(), Base, color, color),
			(auto(1), sdr(), Base, color, color),
			(offer(Some(1), DolbyVision, true), hevc(), Hdr10Plus, missing, missing),
			(offer(None, PreferPlus, false), hevc(), Base, missing, missing),
			(offer(Some(24), Auto, true), hlg(), Base, color, color),
		];
		for (index, (offer, base, format, fallback, production)) in cases.into_iter().enumerate() {
			assert_eq!(
				offer.select(base, Caps::from_wire(0x1f)),
				Selection { format, fallback },
				"synthetic case {index}"
			);
			assert_eq!(
				offer.select(base, Caps::default()),
				Selection {
					format: Base,
					fallback: production
				},
				"production case {index}"
			);
		}
	}

	#[test]
	fn fallback_only_selects_a_format_offered_by_both_sides() {
		let base =
			|| NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, VideoChromaSampling::Yuv420, Default::default()).into();
		let offer = Offer {
			caps: Some(Caps::from_wire(0x09)),
			direct_surface: true,
			..Default::default()
		};
		let selected = offer.select(base(), Caps::from_wire(0x03));
		assert_eq!(
			selected,
			Selection {
				format: Format::Hdr10Plus,
				fallback: Some(Fallback::EncoderUnsupported)
			}
		);
		assert_eq!(offer.select(base(), Caps::from_wire(0x02)).format, Format::Base);
	}
}
