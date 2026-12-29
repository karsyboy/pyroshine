use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Duration;

use crate::Error;
use crate::channel::Channel;
use crate::packet::{Packet, PacketMode};
use crate::protocol::commands::Command;
use crate::protocol::header::CommandHeader;
use crate::protocol::{self, COMMAND_FLAG_ACKNOWLEDGE, PROTOCOL_MAXIMUM_FRAGMENT_COUNT};
use crate::time;

pub const DEFAULT_ROUND_TRIP_TIME: u32 = 500;
pub const DEFAULT_PACKET_THROTTLE: u32 = 32;
pub const PACKET_THROTTLE_SCALE: u32 = 32;
pub const PACKET_THROTTLE_COUNTER: u32 = 7;
pub const PACKET_THROTTLE_ACCELERATION: u32 = 2;
pub const PACKET_THROTTLE_DECELERATION: u32 = 2;
pub const PACKET_THROTTLE_INTERVAL: u32 = 5000;
pub const PACKET_LOSS_SCALE: u32 = 1 << 16;
pub const PACKET_LOSS_INTERVAL: u32 = 10000;
pub const WINDOW_SIZE_SCALE: u32 = 64 * 1024;
pub const TIMEOUT_LIMIT: u32 = 32;
pub const TIMEOUT_MINIMUM: u32 = 5000;
pub const TIMEOUT_MAXIMUM: u32 = 30000;
pub const PING_INTERVAL: u32 = 500;
pub const FREE_UNSEQUENCED_WINDOWS: u16 = 32;
pub const UNSEQUENCED_WINDOW_SIZE: usize = 1024;

/// Identifies one connection of a [`Host`](crate::Host). Once the connection ended, its ID stays
/// invalid: a later connection never gets the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PeerId {
    /// The place in the host's peer array, which is also the number on the wire.
    pub(crate) index: u16,
    /// How many connections used that place before.
    pub(crate) generation: u32,
}

impl std::fmt::Display for PeerId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.index, self.generation)
    }
}

/// The state of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerState {
    /// Waits for the remote host to accept the connection.
    Connecting,
    /// Packets can be sent and received.
    Connected,
    /// Ends once the remote host confirmed it, or no longer answers.
    Disconnecting,
}

/// The states of C ENet that this crate uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    /// A free place.
    Disconnected,
    Connecting,
    /// The remote host asked to connect, and has not confirmed the answer yet.
    AcknowledgingConnect,
    Connected,
    /// Disconnects once all queued commands are acknowledged.
    DisconnectLater,
    Disconnecting,
    /// The connection ended. Its last commands still go out, then the place is free.
    Zombie,
}

/// How a peer adapts to the network: it drops part of the unreliable packets while the round trip
/// takes longer than usual.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Throttle {
    /// Over which time the usual round trip is measured. Default: 5 s.
    pub interval: Duration,
    /// How much more is sent after each good round trip, in steps of 1/32. Default: 2.
    pub acceleration: u32,
    /// How much less is sent after each slow round trip, in steps of 1/32. 0 never drops a packet.
    /// Default: 2.
    pub deceleration: u32,
}

impl Default for Throttle {
    fn default() -> Self {
        Self {
            interval: Duration::from_millis(PACKET_THROTTLE_INTERVAL.into()),
            acceleration: PACKET_THROTTLE_ACCELERATION,
            deceleration: PACKET_THROTTLE_DECELERATION,
        }
    }
}

/// When a peer that no longer answers counts as gone. A command that needs an answer is sent again
/// until then, with waits that grow up to a second. This is checked whenever one is sent again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// The peer can be gone after `minimum` once a command was sent again often enough: n times,
    /// where 2^n is this number. Default: 32, which is 5 times.
    pub limit: u32,
    /// The shortest time without an answer after which the peer is gone. Default: 5 s.
    pub minimum: Duration,
    /// The time without an answer after which the peer is gone, however often a command was sent
    /// again. Default: 30 s.
    pub maximum: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            limit: TIMEOUT_LIMIT,
            minimum: Duration::from_millis(TIMEOUT_MINIMUM.into()),
            maximum: Duration::from_millis(TIMEOUT_MAXIMUM.into()),
        }
    }
}

/// ENet's time: whole milliseconds, in 32 bits.
fn millis(duration: Duration) -> u32 {
    duration.as_millis().try_into().unwrap_or(u32::MAX)
}

#[derive(Debug, Clone)]
pub struct Acknowledgement {
    pub sent_time: u16,
    pub reliable_sequence_number: u16,
    pub channel_id: u8,
}

/// A command waiting to be sent or awaiting acknowledgement.
#[derive(Debug, Clone)]
pub struct OutgoingCommand {
    pub unreliable_sequence_number: u16,
    pub sent_time: u32,
    pub round_trip_timeout: u32,
    pub queue_time: u32,
    pub fragment_offset: u32,
    pub fragment_length: u16,
    pub send_attempts: u16,
    pub header: CommandHeader,
    pub command: Command,
    /// Length of the packet payload (used for flow control accounting).
    /// Zero means no payload data.
    pub packet_data_len: usize,
}

/// An ENet peer representing a remote endpoint.
pub struct Peer {
    pub(crate) id: PeerId,
    pub(crate) state: State,
    pub(crate) address: SocketAddr,
    pub(crate) channels: Vec<Channel>,

    // Connection identifiers.
    pub(crate) connect_id: u32,
    pub(crate) outgoing_peer_id: u16,
    pub(crate) incoming_peer_id: u16,
    pub(crate) outgoing_session_id: u8,
    pub(crate) incoming_session_id: u8,

    // Round-trip time tracking.
    pub(crate) round_trip_time: u32,
    pub(crate) round_trip_time_variance: u32,
    pub(crate) last_round_trip_time: u32,
    pub(crate) last_round_trip_time_variance: u32,
    pub(crate) lowest_round_trip_time: u32,
    pub(crate) highest_round_trip_time_variance: u32,
    /// The newest acknowledgement's round trip, until it is taken.
    pub(crate) measured_round_trip: Option<u32>,

    // Throttling.
    pub(crate) packet_throttle: u32,
    pub(crate) packet_throttle_limit: u32,
    pub(crate) packet_throttle_counter: u32,
    pub(crate) packet_throttle_epoch: u32,
    pub(crate) packet_throttle_interval: u32,
    pub(crate) packet_throttle_acceleration: u32,
    pub(crate) packet_throttle_deceleration: u32,

    // Bandwidth tracking.
    pub(crate) incoming_bandwidth: u32,
    pub(crate) outgoing_bandwidth: u32,
    pub(crate) incoming_bandwidth_throttle_epoch: u32,
    pub(crate) outgoing_bandwidth_throttle_epoch: u32,
    pub(crate) incoming_data_total: u32,
    pub(crate) outgoing_data_total: u32,

    // Timeouts and timing.
    pub(crate) timeout_limit: u32,
    pub(crate) timeout_minimum: u32,
    pub(crate) timeout_maximum: u32,
    pub(crate) ping_interval: u32,
    /// When the last acknowledgement arrived. None before the first one.
    pub(crate) last_acknowledge_time: Option<u32>,
    pub(crate) next_timeout: u32,
    /// When the oldest command that timed out was sent, since the last acknowledgement.
    pub(crate) earliest_timeout: Option<u32>,

    // Packet loss tracking.
    pub(crate) packet_loss_epoch: u32,
    pub(crate) packets_sent: u32,
    pub(crate) packets_lost: u32,
    pub(crate) packet_loss: u32,
    pub(crate) packet_loss_variance: u32,

    // Command queues.
    pub(crate) acknowledgements: VecDeque<Acknowledgement>,
    pub(crate) outgoing_commands: VecDeque<OutgoingCommand>,
    pub(crate) sent_reliable_commands: VecDeque<OutgoingCommand>,

    // MTU and flow control.
    pub(crate) mtu: u32,
    pub(crate) window_size: u32,
    pub(crate) reliable_data_in_transit: u32,
    pub(crate) outgoing_reliable_sequence_number: u16,
    pub(crate) incoming_unsequenced_group: u16,
    pub(crate) outgoing_unsequenced_group: u16,
    pub(crate) unsequenced_window: [u32; UNSEQUENCED_WINDOW_SIZE / 32],

    // What the connect or disconnect_later carries.
    pub(crate) event_data: u32,
    pub(crate) total_waiting_data: usize,
}

impl Peer {
    pub(crate) fn new(id: PeerId, address: SocketAddr) -> Self {
        Self {
            id,
            state: State::Disconnected,
            address,
            channels: Vec::new(),
            connect_id: 0,
            outgoing_peer_id: protocol::PROTOCOL_MAXIMUM_PEER_ID as u16,
            incoming_peer_id: id.index,
            outgoing_session_id: 0xFF,
            incoming_session_id: 0xFF,
            round_trip_time: DEFAULT_ROUND_TRIP_TIME,
            round_trip_time_variance: 0,
            last_round_trip_time: DEFAULT_ROUND_TRIP_TIME,
            last_round_trip_time_variance: 0,
            lowest_round_trip_time: DEFAULT_ROUND_TRIP_TIME,
            highest_round_trip_time_variance: 0,
            measured_round_trip: None,
            packet_throttle: DEFAULT_PACKET_THROTTLE,
            packet_throttle_limit: PACKET_THROTTLE_SCALE,
            packet_throttle_counter: 0,
            packet_throttle_epoch: 0,
            packet_throttle_interval: PACKET_THROTTLE_INTERVAL,
            packet_throttle_acceleration: PACKET_THROTTLE_ACCELERATION,
            packet_throttle_deceleration: PACKET_THROTTLE_DECELERATION,
            incoming_bandwidth: 0,
            outgoing_bandwidth: 0,
            incoming_bandwidth_throttle_epoch: 0,
            outgoing_bandwidth_throttle_epoch: 0,
            incoming_data_total: 0,
            outgoing_data_total: 0,
            timeout_limit: TIMEOUT_LIMIT,
            timeout_minimum: TIMEOUT_MINIMUM,
            timeout_maximum: TIMEOUT_MAXIMUM,
            ping_interval: PING_INTERVAL,
            last_acknowledge_time: None,
            next_timeout: 0,
            earliest_timeout: None,
            packet_loss_epoch: 0,
            packets_sent: 0,
            packets_lost: 0,
            packet_loss: 0,
            packet_loss_variance: 0,
            acknowledgements: VecDeque::new(),
            outgoing_commands: VecDeque::new(),
            sent_reliable_commands: VecDeque::new(),
            mtu: protocol::PROTOCOL_MAXIMUM_MTU,
            window_size: protocol::PROTOCOL_MAXIMUM_WINDOW_SIZE,
            reliable_data_in_transit: 0,
            outgoing_reliable_sequence_number: 0,
            incoming_unsequenced_group: 0,
            outgoing_unsequenced_group: 0,
            unsequenced_window: [0; UNSEQUENCED_WINDOW_SIZE / 32],
            event_data: 0,
            total_waiting_data: 0,
        }
    }

    /// Get the peer's ID.
    pub fn id(&self) -> PeerId {
        self.id
    }

    /// Get the state of the connection.
    pub fn state(&self) -> PeerState {
        match self.state {
            State::Connecting | State::AcknowledgingConnect => PeerState::Connecting,
            State::Connected => PeerState::Connected,
            _ => PeerState::Disconnecting,
        }
    }

    /// Whether the host's user knows this connection: it asked for it, or was told about it, and
    /// was not told that it ended.
    pub(crate) fn is_known(&self) -> bool {
        matches!(
            self.state,
            State::Connecting | State::Connected | State::DisconnectLater | State::Disconnecting
        )
    }

    /// Get the peer's remote address.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Move the peer to a new address, for a client whose address changed: datagrams from the new
    /// address are the peer's from now on, and the peer's sends go there. The caller decides
    /// whether the new address is trustworthy.
    pub fn set_address(&mut self, address: SocketAddr) {
        self.address = address;
    }

    /// Get the mean round-trip time.
    pub fn round_trip_time(&self) -> Duration {
        Duration::from_millis(self.round_trip_time.into())
    }

    /// Take the round trip that the newest acknowledgement measured. None when nothing was
    /// acknowledged since the last call.
    ///
    /// [`Self::round_trip_time`] is a mean in whole milliseconds, moved by an eighth of the
    /// difference each time, so it can stay up to 7 ms off.
    pub fn take_measured_round_trip(&mut self) -> Option<Duration> {
        let measured = self.measured_round_trip.take()?;
        Some(Duration::from_millis(measured.into()))
    }

    /// Get the number of channels.
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// Get the MTU.
    pub fn mtu(&self) -> u32 {
        self.mtu
    }

    /// Set how the peer adapts to the network, on both sides of the connection.
    pub fn set_throttle(&mut self, throttle: Throttle) {
        let interval = millis(throttle.interval);
        let Throttle {
            acceleration,
            deceleration,
            ..
        } = throttle;
        self.packet_throttle_interval = interval;
        self.packet_throttle_acceleration = acceleration;
        self.packet_throttle_deceleration = deceleration;

        let header = CommandHeader {
            command: protocol::COMMAND_THROTTLE_CONFIGURE | COMMAND_FLAG_ACKNOWLEDGE,
            channel_id: 0xFF,
            reliable_sequence_number: 0, // assigned when queued
        };
        let command = Command::ThrottleConfigure {
            packet_throttle_interval: interval,
            packet_throttle_acceleration: acceleration,
            packet_throttle_deceleration: deceleration,
        };
        self.queue_outgoing_command(header, command, 0);
    }

    /// Set when the peer counts as gone.
    pub fn set_timeouts(&mut self, timeouts: Timeouts) {
        self.timeout_limit = timeouts.limit;
        self.timeout_minimum = millis(timeouts.minimum);
        self.timeout_maximum = millis(timeouts.maximum);
    }

    /// Set how long the connection may be quiet before a ping tests it. Default: 500 ms.
    pub fn set_ping_interval(&mut self, interval: Duration) {
        self.ping_interval = millis(interval).max(1);
    }

    /// Queue a packet for the given channel. It goes out with the next [`Host::recv`] or
    /// [`Host::flush`].
    ///
    /// [`Host::recv`]: crate::Host::recv
    /// [`Host::flush`]: crate::Host::flush
    pub fn send(&mut self, channel_id: u8, packet: Packet) -> Result<(), Error> {
        if self.state != State::Connected {
            return Err(Error::PeerNotConnected);
        }
        if channel_id as usize >= self.channels.len() {
            return Err(Error::InvalidChannel(channel_id));
        }

        let mode = packet.mode();
        let data = packet.into_data();
        let data_len = data.len();

        // Check if we need fragmentation.
        let command_overhead = match mode {
            PacketMode::ReliableSequenced => {
                protocol::COMMAND_SIZES[protocol::COMMAND_SEND_RELIABLE as usize]
            }
            PacketMode::UnreliableSequenced => {
                protocol::COMMAND_SIZES[protocol::COMMAND_SEND_UNRELIABLE as usize]
            }
            PacketMode::Unsequenced => {
                protocol::COMMAND_SIZES[protocol::COMMAND_SEND_UNSEQUENCED as usize]
            }
            PacketMode::UnreliableFragment => {
                protocol::COMMAND_SIZES[protocol::COMMAND_SEND_UNRELIABLE as usize]
            }
        };

        // Protocol header (4 bytes) + command overhead + data must fit in MTU.
        let max_payload = self.mtu as usize - 4 - command_overhead;

        if data_len <= max_payload {
            // Send as a single command.
            self.queue_data_command(channel_id, mode, data)?;
        } else {
            // Only ReliableSequenced and UnreliableFragment support fragmentation.
            // UnreliableSequenced and Unsequenced modes have no fragment command in ENet.
            match mode {
                PacketMode::ReliableSequenced | PacketMode::UnreliableFragment => {
                    self.queue_fragmented_command(channel_id, mode, &data)?;
                }
                _ => {
                    return Err(Error::PacketTooLarge {
                        size: data_len,
                        max: max_payload,
                    });
                }
            }
        }

        Ok(())
    }

    fn queue_data_command(
        &mut self,
        channel_id: u8,
        mode: PacketMode,
        data: Vec<u8>,
    ) -> Result<(), Error> {
        let data_len = data.len();
        match mode {
            PacketMode::ReliableSequenced => {
                let header = CommandHeader {
                    command: protocol::COMMAND_SEND_RELIABLE | COMMAND_FLAG_ACKNOWLEDGE,
                    channel_id,
                    reliable_sequence_number: 0, // assigned when queued
                };
                let command = Command::SendReliable {
                    data_length: data_len as u16,
                    data,
                };
                self.queue_outgoing_command(header, command, data_len);
            }
            PacketMode::UnreliableSequenced => {
                let channel = &mut self.channels[channel_id as usize];
                channel.outgoing_unreliable_sequence_number =
                    channel.outgoing_unreliable_sequence_number.wrapping_add(1);
                let unreliable_seq = channel.outgoing_unreliable_sequence_number;
                let reliable_seq = channel.outgoing_reliable_sequence_number;

                let header = CommandHeader {
                    command: protocol::COMMAND_SEND_UNRELIABLE,
                    channel_id,
                    reliable_sequence_number: reliable_seq,
                };
                let command = Command::SendUnreliable {
                    unreliable_sequence_number: unreliable_seq,
                    data_length: data_len as u16,
                    data,
                };
                self.queue_outgoing_command(header, command, data_len);
            }
            PacketMode::Unsequenced => {
                self.outgoing_unsequenced_group = self.outgoing_unsequenced_group.wrapping_add(1);
                let group = self.outgoing_unsequenced_group;
                let reliable_seq =
                    self.channels[channel_id as usize].outgoing_reliable_sequence_number;

                let header = CommandHeader {
                    command: protocol::COMMAND_SEND_UNSEQUENCED
                        | protocol::COMMAND_FLAG_UNSEQUENCED,
                    channel_id,
                    reliable_sequence_number: reliable_seq,
                };
                let command = Command::SendUnsequenced {
                    unsequenced_group: group,
                    data_length: data_len as u16,
                    data,
                };
                self.queue_outgoing_command(header, command, data_len);
            }
            PacketMode::UnreliableFragment => {
                // For packets that fit in MTU, send as regular unreliable.
                let channel = &mut self.channels[channel_id as usize];
                channel.outgoing_unreliable_sequence_number =
                    channel.outgoing_unreliable_sequence_number.wrapping_add(1);
                let unreliable_seq = channel.outgoing_unreliable_sequence_number;
                let reliable_seq = channel.outgoing_reliable_sequence_number;

                let header = CommandHeader {
                    command: protocol::COMMAND_SEND_UNRELIABLE,
                    channel_id,
                    reliable_sequence_number: reliable_seq,
                };
                let command = Command::SendUnreliable {
                    unreliable_sequence_number: unreliable_seq,
                    data_length: data_len as u16,
                    data,
                };
                self.queue_outgoing_command(header, command, data_len);
            }
        }
        Ok(())
    }

    fn queue_fragmented_command(
        &mut self,
        channel_id: u8,
        mode: PacketMode,
        data: &[u8],
    ) -> Result<(), Error> {
        let fragment_command_size =
            protocol::COMMAND_SIZES[protocol::COMMAND_SEND_FRAGMENT as usize];
        let fragment_payload_max = self.mtu as usize - 4 - fragment_command_size;
        if fragment_payload_max == 0 {
            return Err(Error::PacketTooLarge {
                size: data.len(),
                max: 0,
            });
        }

        let fragment_count = data.len().div_ceil(fragment_payload_max);
        if fragment_count > PROTOCOL_MAXIMUM_FRAGMENT_COUNT as usize {
            return Err(Error::PacketTooLarge {
                size: data.len(),
                max: PROTOCOL_MAXIMUM_FRAGMENT_COUNT as usize * fragment_payload_max,
            });
        }

        let is_reliable = matches!(mode, PacketMode::ReliableSequenced);
        let command_type = if is_reliable {
            protocol::COMMAND_SEND_FRAGMENT
        } else {
            protocol::COMMAND_SEND_UNRELIABLE_FRAGMENT
        };

        // The start_sequence_number is the number of the first fragment: a reliable fragment takes a
        // reliable number of its own when it is queued, unreliable ones share one number.
        let channel = &mut self.channels[channel_id as usize];
        let last_reliable = channel.outgoing_reliable_sequence_number;
        let start_sequence_number = if is_reliable {
            last_reliable.wrapping_add(1)
        } else {
            channel.outgoing_unreliable_sequence_number =
                channel.outgoing_unreliable_sequence_number.wrapping_add(1);
            channel.outgoing_unreliable_sequence_number
        };

        let total_length = data.len() as u32;

        for i in 0..fragment_count {
            let offset = i * fragment_payload_max;
            let length = std::cmp::min(fragment_payload_max, data.len() - offset);
            let fragment_data = data[offset..offset + length].to_vec();

            let mut cmd_flags = command_type;
            if is_reliable {
                cmd_flags |= COMMAND_FLAG_ACKNOWLEDGE;
            }

            let header = CommandHeader {
                command: cmd_flags,
                channel_id,
                // The receiver orders unreliable packets by the reliable one before them.
                reliable_sequence_number: last_reliable,
            };

            let fragment_data_len = fragment_data.len();
            let command = if is_reliable {
                Command::SendFragment {
                    start_sequence_number,
                    data_length: length as u16,
                    fragment_count: fragment_count as u32,
                    fragment_number: i as u32,
                    total_length,
                    fragment_offset: offset as u32,
                    data: fragment_data,
                }
            } else {
                Command::SendUnreliableFragment {
                    start_sequence_number,
                    data_length: length as u16,
                    fragment_count: fragment_count as u32,
                    fragment_number: i as u32,
                    total_length,
                    fragment_offset: offset as u32,
                    data: fragment_data,
                }
            };

            self.queue_outgoing_command(header, command, fragment_data_len);
        }

        Ok(())
    }

    /// Tell the remote host that the connection ends.
    pub(crate) fn disconnect(&mut self, data: u32) {
        // Without a connection there is nothing to confirm: tell it once.
        let (state, flag) = match self.state {
            State::Connected | State::DisconnectLater => {
                (State::Disconnecting, COMMAND_FLAG_ACKNOWLEDGE)
            }
            State::Connecting | State::AcknowledgingConnect => {
                (State::Zombie, protocol::COMMAND_FLAG_UNSEQUENCED)
            }
            State::Disconnected | State::Disconnecting | State::Zombie => return,
        };
        self.state = state;
        self.queue_disconnect(flag, data);
    }

    /// [`Self::disconnect`] once all queued commands are acknowledged.
    pub(crate) fn disconnect_later(&mut self, data: u32) {
        if matches!(self.state, State::Connected | State::DisconnectLater)
            && self.has_outgoing_commands()
        {
            self.state = State::DisconnectLater;
            self.event_data = data;
        } else {
            self.disconnect(data);
        }
    }

    /// Queue a disconnect command. `flag` tells whether the remote host confirms it.
    pub(crate) fn queue_disconnect(&mut self, flag: u8, data: u32) {
        let header = CommandHeader {
            command: protocol::COMMAND_DISCONNECT | flag,
            channel_id: 0xFF,
            reliable_sequence_number: 0,
        };
        self.queue_outgoing_command(header, Command::Disconnect { data }, 0);
    }

    pub(crate) fn clear_queues(&mut self) {
        self.acknowledgements.clear();
        self.outgoing_commands.clear();
        self.sent_reliable_commands.clear();
    }

    /// Free the place for another connection.
    pub(crate) fn reset(&mut self) {
        // Changed session IDs prevent stale packets from being accepted.
        let next_session = |id: u8| id.wrapping_add(1) & 0x03;
        let id = PeerId {
            generation: self.id.generation.wrapping_add(1),
            ..self.id
        };
        *self = Self {
            outgoing_session_id: next_session(self.outgoing_session_id),
            incoming_session_id: next_session(self.incoming_session_id),
            ..Self::new(id, self.address)
        };
    }

    pub(crate) fn queue_outgoing_command(
        &mut self,
        mut header: CommandHeader,
        command: Command,
        packet_data_len: usize,
    ) {
        // Extract fragment_offset from fragment commands so throttle logic
        // can distinguish first fragment (offset == 0) from subsequent ones.
        let fragment_offset = match &command {
            Command::SendFragment {
                fragment_offset, ..
            }
            | Command::SendUnreliableFragment {
                fragment_offset, ..
            } => *fragment_offset,
            _ => 0,
        };

        // Extract unreliable_sequence_number so fragment group drop logic
        // can correctly identify which commands belong to the same group.
        let unreliable_sequence_number = match &command {
            Command::SendUnreliable {
                unreliable_sequence_number,
                ..
            } => *unreliable_sequence_number,
            // Unreliable fragments use start_sequence_number for group identity.
            Command::SendUnreliableFragment {
                start_sequence_number,
                ..
            } => *start_sequence_number,
            // Unsequenced packets use their group number so consecutive
            // unsequenced packets aren't wrongly dropped together.
            Command::SendUnsequenced {
                unsequenced_group, ..
            } => *unsequenced_group,
            _ => 0,
        };

        // A command that must be acknowledged takes the next number of its channel here, so the
        // numbers follow the order in which commands were queued.
        if header.needs_acknowledge() {
            let last = match self.channels.get_mut(header.channel_id as usize) {
                Some(channel) => &mut channel.outgoing_reliable_sequence_number,
                None => &mut self.outgoing_reliable_sequence_number,
            };
            *last = last.wrapping_add(1);
            header.reliable_sequence_number = *last;
        }

        let outgoing = OutgoingCommand {
            unreliable_sequence_number,
            sent_time: 0,
            round_trip_timeout: 0,
            queue_time: 0,
            fragment_offset,
            fragment_length: 0,
            send_attempts: 0,
            header,
            command,
            packet_data_len,
        };
        self.outgoing_commands.push_back(outgoing);
    }

    pub(crate) fn queue_acknowledgement(
        &mut self,
        channel_id: u8,
        reliable_sequence_number: u16,
        sent_time: u16,
    ) {
        self.acknowledgements.push_back(Acknowledgement {
            sent_time,
            reliable_sequence_number,
            channel_id,
        });
    }

    /// Perform throttle adjustment based on measured RTT.
    pub(crate) fn throttle(&mut self, rtt: u32) -> i32 {
        if self.last_round_trip_time <= self.last_round_trip_time_variance {
            self.packet_throttle = self.packet_throttle_limit;
            return 0;
        }

        if rtt <= self.last_round_trip_time {
            self.packet_throttle += self.packet_throttle_acceleration;
            if self.packet_throttle > self.packet_throttle_limit {
                self.packet_throttle = self.packet_throttle_limit;
            }
            return 1;
        }

        if rtt > self.last_round_trip_time + 2 * self.last_round_trip_time_variance {
            if self.packet_throttle > self.packet_throttle_deceleration {
                self.packet_throttle -= self.packet_throttle_deceleration;
            } else {
                self.packet_throttle = 0;
            }
            return -1;
        }

        0
    }

    /// Check if the peer has outgoing commands.
    pub(crate) fn has_outgoing_commands(&self) -> bool {
        !self.outgoing_commands.is_empty()
            || !self.sent_reliable_commands.is_empty()
            || !self.acknowledgements.is_empty()
    }

    /// Initialize channels for this peer.
    pub(crate) fn setup_channels(&mut self, channel_count: usize) {
        self.channels.clear();
        for _ in 0..channel_count {
            self.channels.push(Channel::default());
        }
    }

    /// Update the round-trip time with that of a command acknowledged at `now`.
    pub(crate) fn update_round_trip_time(&mut self, round_trip_time: u32, now: u32) {
        self.measured_round_trip = Some(round_trip_time);
        if self.last_acknowledge_time.is_some() {
            self.throttle(round_trip_time);
            let diff = round_trip_time.abs_diff(self.round_trip_time);
            self.round_trip_time_variance -= self.round_trip_time_variance / 4;
            self.round_trip_time_variance += diff / 4;
            if round_trip_time >= self.round_trip_time {
                self.round_trip_time += diff / 8;
            } else {
                self.round_trip_time -= diff / 8;
            }
        } else {
            self.round_trip_time = round_trip_time;
            self.round_trip_time_variance = round_trip_time.div_ceil(2);
        }
        self.last_acknowledge_time = Some(now);

        if self.round_trip_time < self.lowest_round_trip_time {
            self.lowest_round_trip_time = self.round_trip_time;
        }

        if self.round_trip_time_variance > self.highest_round_trip_time_variance {
            self.highest_round_trip_time_variance = self.round_trip_time_variance;
        }

        if self.packet_throttle_epoch == 0
            || time::time_difference(now, self.packet_throttle_epoch)
                >= self.packet_throttle_interval
        {
            self.last_round_trip_time = self.lowest_round_trip_time;
            self.last_round_trip_time_variance =
                std::cmp::max(self.highest_round_trip_time_variance, 1);
            self.lowest_round_trip_time = self.round_trip_time;
            self.highest_round_trip_time_variance = self.round_trip_time_variance;
            self.packet_throttle_epoch = now;
        }

        tracing::debug!(
            peer_id = %self.id,
            rtt_ms = self.round_trip_time,
            variance_ms = self.round_trip_time_variance,
            "RTT updated"
        );
    }
}
