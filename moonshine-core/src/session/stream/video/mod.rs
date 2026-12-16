pub mod pyrowave_protocol;
pub mod rate;

mod diagnostics;
pub(crate) mod fec;
mod format;
mod gso_socket;
pub(crate) mod link_budget;
mod pacing_timer;
mod packetizer;
mod pipeline;
pub(crate) mod pyrowave;
mod qdisc_stats;
mod rtp_clock;
pub use link_budget::PyroWavePacing;
pub use pipeline::ConversionQueueMode;
pub use pipeline::{EncoderBackend, EncoderPreference, EncoderTable};
pub(crate) use pipeline::{convert, dmabuf, encode_caps, nvenc, vaapi};
pub use pyrowave::PyroWaveQueueMode;
mod shard_batch;
// The UDP bandwidth calibration probe (`crate::calibration`) reuses the
// production sender so its datagrams leave with the stream's GSO cadence and pacing.
pub use fec::FecMode;
pub use format::{
	BitDepth, ChromaFormat, ColorPrimaries, ColorRange, MatrixCoefficients, NegotiatedVideoFormat,
	PYROWAVE_BITSTREAM_FORMAT, TransferFunction, VideoChromaSampling, VideoCodec, VideoDynamicRange, VideoFormat,
};
pub(crate) use gso_socket::{FramePacing, UdpGsoSocket};
pub(crate) use pacing_timer::PacingTimer;
pub(crate) use packetizer::wire_shard_size;
pub(crate) use pipeline::KcmpProbe;
pub(crate) use shard_batch::{NetworkCredit, ShardBuf};

#[cfg(test)]
mod tests;

mod config;
mod context;
mod delivery;
mod handle;
mod stats;
mod stream;

pub use self::config::{VideoStreamConfig, video_bitrate_within};
pub use self::context::VideoStreamContext;
pub(in crate::session::stream) use self::delivery::VideoPacketMessage;
pub(in crate::session::stream) use self::handle::VideoReconfigureCommand;
pub(crate) use self::handle::VideoStreamHandle;
pub use self::stats::FrameStats;
pub(crate) use self::stream::VideoStream;
