//! Packet transport of the video stream.
//!
//! An encoded frame becomes a [`shard_batch::ShardBatch`]: `packetizer` frames
//! and encrypts it, `fec` sets its parity, and `delivery` sends it through
//! `gso_socket`, which paces it within the host's `link_budget`. `packet_size` holds the rules for packets larger than usual.
//! Dropping or finishing a batch releases the frame credit it carries, so
//! network backpressure reaches capture admission.

mod delivery;
pub(crate) mod fec;
pub(in crate::session::stream::video) mod fec_pool;
pub(in crate::session::stream::video) mod gso_socket;
pub(crate) mod link_budget;
pub(in crate::session::stream::video) mod loss_pace;
pub(crate) mod packet_size;
pub(in crate::session::stream::video) mod packetizer;
pub(in crate::session::stream::video) mod qdisc_stats;
mod route;
pub(in crate::session::stream) mod rtp_clock;
pub(in crate::session::stream::video) mod shard_batch;

pub(in crate::session::stream::video) use self::delivery::PacketSender;
pub(in crate::session::stream) use self::delivery::VideoPacketMessage;
pub(crate) use self::packetizer::foundation::limit_packet_size as limit_foundation_packet_size;
pub(crate) use self::shard_batch::NetworkCredit;
