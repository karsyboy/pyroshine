//! The video stream: negotiated format, encoding pipeline and packet transport.
//!
//! - `context`, `format` and `config` describe what is encoded.
//! - `stream` creates the socket and spawns the workers; `handle` commands
//!   them.
//! - `pipeline` turns captured frames into encoded packets.
//! - `adaptation` lowers the bitrate while the network cannot carry it.
//! - `transport` packetizes, protects, paces and sends them. It never touches
//!   GPU resources: a batch carries the frame credit that its release returns
//!   to the pipeline.

pub(crate) mod adaptation;
mod config;
mod context;
mod diagnostics;
mod format;
mod handle;
pub(crate) mod picture_protocol;
mod pipeline;
pub(crate) mod pipeline_rates;
pub(crate) mod pyrowave;
pub mod pyrowave_protocol;
pub mod rate;
mod stats;
mod stream;
pub(crate) mod transport;

#[cfg(test)]
mod tests;

pub use self::config::{VideoStreamConfig, video_bitrate_within};
pub use self::context::VideoStreamContext;
pub use self::format::{
	BitDepth, ChromaFormat, ColorPrimaries, ColorRange, DynamicHdr, MatrixCoefficients, NegotiatedVideoFormat,
	PYROWAVE_BITSTREAM_FORMAT, TransferFunction, VideoChromaSampling, VideoCodec, VideoDynamicRange, VideoFormat,
};
pub(crate) use self::handle::VideoStreamHandle;
pub(crate) use self::pipeline::KcmpProbe;
pub(crate) use self::pipeline::backend::PROBE_EXTENT;
pub use self::pipeline::{
	CodedLimit, ConversionQueueMode, EncoderBackend, EncoderPreference, EncoderTable, PackedProfile, PictureModes,
};
pub(crate) use self::pipeline::{convert, dmabuf, encode_caps, nvenc, vaapi};
pub use self::pyrowave::PyroWaveQueueMode;
pub(crate) use self::stats::ClientTelemetry;
pub use self::stats::FrameStats;
pub(crate) use self::stream::{VideoStream, VideoStreamIo};
pub use self::transport::fec::FecMode;
pub use self::transport::link_budget::PyroWavePacing;
