//! Image descriptions: what a client says its pixels mean.

use crate::session::capture::frame::FrameColorSpace;
use crate::session::display_luminance::DisplayLuminance;

pub(super) fn supported_description(desc: ImageDescription, luminances: Option<(u32, u32, u32)>) -> bool {
	match (desc.primaries, desc.transfer_function) {
		(Primaries::Bt2020, TransferFunction::St2084Pq) => {
			// PQ is absolute. Keep the stream's reference white at 203 nits;
			// arbitrary viewing-condition adaptation is not implemented.
			luminances.is_none_or(|(min, _, reference)| min <= 50 && reference == 203)
		},
		(Primaries::Srgb, TransferFunction::Srgb | TransferFunction::Gamma22 | TransferFunction::ScrgbLinear) => {
			// The native encoder's linear unit is 80 nits. Do not silently
			// accept another scale: it would change highlights at capture.
			luminances.is_none_or(|(min, max, reference)| min <= 2000 && max == 80 && reference == 80)
		},
		_ => false,
	}
}

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

/// Transfer function as declared by a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferFunction {
	Srgb,
	Gamma22,
	St2084Pq,
	/// Linear light with extended range (scRGB). Values may exceed 1.0 to
	/// represent HDR highlights above SDR white. Paired with BT.709 primaries.
	ScrgbLinear,
}

/// Color primaries as declared by a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Primaries {
	Srgb,
	Bt2020,
}

/// A resolved image description created from parametric parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageDescription {
	pub transfer_function: TransferFunction,
	pub primaries: Primaries,
	/// Maximum content light level in cd/m² (nits), if declared.
	pub max_cll: Option<u32>,
	/// Maximum frame-average light level in cd/m² (nits), if declared.
	pub max_fall: Option<u32>,
	/// Mastering display luminance (min, max) in 0.0001 cd/m² units, if declared.
	pub mastering_luminance: Option<(u32, u32)>,
	/// Mastering display primaries [(Rx,Ry), (Gx,Gy), (Bx,By)] in 0.00002 units.
	pub mastering_primaries: Option<[(u32, u32); 3]>,
	/// White point (x, y) in 0.00002 units.
	pub white_point: Option<(u32, u32)>,
}

impl ImageDescription {
	pub fn srgb() -> Self {
		Self {
			transfer_function: TransferFunction::Srgb,
			primaries: Primaries::Srgb,
			max_cll: None,
			max_fall: None,
			mastering_luminance: None,
			mastering_primaries: None,
			white_point: None,
		}
	}

	pub fn bt2020_pq() -> Self {
		Self {
			transfer_function: TransferFunction::St2084Pq,
			primaries: Primaries::Bt2020,
			max_cll: None,
			max_fall: None,
			mastering_luminance: None,
			mastering_primaries: None,
			white_point: None,
		}
	}

	/// BT.2020 PQ drawn for what `display` shows.
	pub fn bt2020_pq_for(display: DisplayLuminance) -> Self {
		Self {
			max_cll: Some(display.peak),
			max_fall: Some(display.full_frame),
			mastering_luminance: Some((display.min, display.peak * 10_000)),
			..Self::bt2020_pq()
		}
	}

	pub fn scrgb_linear() -> Self {
		Self {
			transfer_function: TransferFunction::ScrgbLinear,
			primaries: Primaries::Srgb,
			max_cll: None,
			max_fall: None,
			mastering_luminance: None,
			mastering_primaries: None,
			white_point: None,
		}
	}

	pub fn to_frame_color_space(self) -> FrameColorSpace {
		match (self.primaries, self.transfer_function) {
			(Primaries::Bt2020, TransferFunction::St2084Pq) => FrameColorSpace::Bt2020Pq,
			(Primaries::Srgb, TransferFunction::ScrgbLinear) => FrameColorSpace::ScrgbLinear,
			(Primaries::Srgb, TransferFunction::Gamma22) => FrameColorSpace::Gamma22,
			_ => FrameColorSpace::Srgb,
		}
	}
}

/// Builder state while creating a parametric image description.
#[derive(Debug, Default)]
pub(crate) struct CreatorParams {
	pub(super) luminances: Option<(u32, u32, u32)>,
	pub(super) transfer_function: Option<TransferFunction>,
	pub(super) primaries: Option<Primaries>,
	pub(super) max_cll: Option<u32>,
	pub(super) max_fall: Option<u32>,
	pub(super) mastering_luminance: Option<(u32, u32)>,
	/// Mastering display primaries [(Rx,Ry), (Gx,Gy), (Bx,By)] in 0.00002 units.
	pub(super) mastering_primaries: Option<[(u32, u32); 3]>,
	/// White point (x, y) in 0.00002 units.
	pub(super) white_point: Option<(u32, u32)>,
}
