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
pub(crate) mod packed_chroma;
pub(crate) mod path_test;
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
pub use self::context::{DolbyVisionProfile, VideoStreamContext};
pub use self::format::{
	BitDepth, ChromaFormat, ColorPrimaries, ColorRange, MatrixCoefficients, NegotiatedVideoFormat, TransferFunction,
	VideoChromaSampling, VideoCodec, VideoDynamicRange, VideoFormat,
};
pub(crate) use self::handle::VideoStreamHandle;
pub(crate) use self::pipeline::KcmpProbe;
pub use self::pipeline::{ConversionQueueMode, EncoderBackend, EncoderPreference, EncoderTable};
pub(crate) use self::pipeline::{color_description_for, convert, dmabuf, encode_caps, nvenc, vaapi};
pub use self::pyrowave::PyroWaveQueueMode;
pub(crate) use self::stats::ClientTelemetry;
pub use self::stats::FrameStats;
pub(crate) use self::stream::{VideoStream, VideoStreamIo};
pub use self::transport::fec::FecMode;
pub use self::transport::link_budget::PyroWavePacing;
#[cfg(test)]
pub(crate) use self::transport::packetizer::measurement_allocator;
