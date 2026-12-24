//! What a GPU's encoders can carry in a stream beyond the stock formats.

use serde::{Deserialize, Serialize};

/// Found by the startup probe and kept with the [`EncoderTable`](super::EncoderTable);
/// empty when no probe ran, so that nothing is offered untested.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PictureModes {
	/// HDR can be HLG: a 10-bit encoder exists and the conversion to HLG passed
	/// its self-check.
	pub hlg: bool,
}
