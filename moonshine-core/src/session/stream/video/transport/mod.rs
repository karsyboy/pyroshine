//! Packet transport of the video stream.
//!
//! An encoded frame becomes a [`shard_batch::ShardBatch`]: `packetizer` frames
//! and encrypts it, `fec` sets its parity, and `delivery` sends it through
//! `gso_socket`, paced by `pacing_timer` within the host's `link_budget`.
//! Dropping or finishing a batch releases the frame credit it carries, so
//! network backpressure reaches capture admission.

mod delivery;
pub(crate) mod fec;
pub(in crate::session::stream::video) mod fec_pool;
pub(in crate::session::stream::video) mod gso_socket;
pub(crate) mod link_budget;
mod pacing_timer;
pub(in crate::session::stream::video) mod packetizer;
pub(in crate::session::stream::video) mod qdisc_stats;
pub(in crate::session::stream::video) mod rtp_clock;
pub(in crate::session::stream::video) mod shard_batch;

pub(in crate::session::stream::video) use self::delivery::PacketSender;
pub(in crate::session::stream) use self::delivery::VideoPacketMessage;
// The UDP bandwidth calibration probe (`crate::calibration`) reuses the
// production sender so its datagrams leave with the stream's GSO cadence and pacing.
pub(crate) use self::gso_socket::{FramePacing, SendStats, UdpGsoSocket};
pub(crate) use self::pacing_timer::PacingTimer;
pub(crate) use self::packetizer::wire_shard_size;
pub(crate) use self::shard_batch::{NetworkCredit, ShardBatch, ShardBuf};
