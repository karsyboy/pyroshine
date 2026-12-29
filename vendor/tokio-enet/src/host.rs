use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::Error;
use crate::channel::{
    Channel, IncomingCommand, IncomingFragment, PEER_RELIABLE_WINDOW_SIZE, is_newer,
};
use crate::compressor::Compressor;
use crate::packet::{Packet, PacketMode};
use crate::peer::{self, Peer, PeerId, State};
use crate::protocol::codec;
use crate::protocol::commands::Command;
use crate::protocol::header::{CommandHeader, ProtocolHeader};
use crate::protocol::{self, COMMAND_FLAG_ACKNOWLEDGE};
use crate::socket::{EnetSocket, UdpSocketImpl};
use crate::time;

// Host constants matching C ENet.
const HOST_DEFAULT_MTU: u32 = 1392;
const HOST_BANDWIDTH_THROTTLE_INTERVAL: u32 = 1000;

/// Up to how many milliseconds the wait for an acknowledgement grows with each resend.
const MAXIMUM_BACKOFF: u32 = 1000;
const HOST_DEFAULT_MAXIMUM_PACKET_SIZE: usize = 32 * 1024 * 1024;
const HOST_DEFAULT_MAXIMUM_WAITING_DATA: usize = 32 * 1024 * 1024;

/// Events returned by [`Host::recv`].
#[derive(Debug, Clone)]
#[must_use]
#[non_exhaustive]
pub enum Event {
    /// A connection is ready, whichever side asked for it.
    Connect { peer_id: PeerId, data: u32 },
    /// A connection ended: the remote host closed it, it confirmed a disconnect of this host, or it
    /// no longer answers. `data` is what the remote host sent along, or 0.
    Disconnect { peer_id: PeerId, data: u32 },
    /// A packet has been received from a peer.
    Receive {
        peer_id: PeerId,
        channel_id: u8,
        packet: Packet,
    },
    /// A datagram that [`HostConfig::intercept`] claimed, before ENet read it.
    Intercepted { address: SocketAddr, data: Vec<u8> },
}

/// Configuration for creating a host: its limits. Where the host sends and receives is the
/// constructor's argument ([`Host::bind`] or [`Host::from_socket`]).
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// Maximum number of peers. Default: 1.
    pub peer_count: usize,
    /// Maximum channels per peer. Default: 1.
    pub channel_limit: usize,
    /// Incoming bandwidth limit in bytes/sec. 0 = unlimited.
    pub incoming_bandwidth: u32,
    /// Outgoing bandwidth limit in bytes/sec. 0 = unlimited.
    pub outgoing_bandwidth: u32,
    /// Claims datagrams that are not ENet's, such as another protocol sharing the port: a
    /// datagram it returns true for is returned as [`Event::Intercepted`] and ENet never reads
    /// it. Default: none.
    pub intercept: Option<fn(&[u8]) -> bool>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            peer_count: 1,
            channel_limit: 1,
            incoming_bandwidth: 0,
            outgoing_bandwidth: 0,
            intercept: None,
        }
    }
}

/// An ENet host for communicating with peers.
///
/// A host has no task of its own: its connections only live while [`Self::recv`] is awaited. Await
/// it in a loop, also when the host only sends.
pub struct Host {
    socket: EnetSocket,
    intercept: Option<fn(&[u8]) -> bool>,
    peers: Vec<Peer>,
    channel_limit: usize,
    incoming_bandwidth: u32,
    outgoing_bandwidth: u32,
    mtu: u32,
    random_seed: u32,
    service_time: u32,
    /// Epoch instant for converting real time to ENet millisecond time.
    epoch: Instant,
    /// Bandwidth throttling.
    bandwidth_throttle_epoch: u32,
    recalculate_bandwidth_limits: bool,
    /// Compressor.
    compressor: Option<Box<dyn Compressor>>,
    /// Maximum packet size.
    maximum_packet_size: usize,
    maximum_waiting_data: usize,
    duplicate_peers: usize,
    /// Receive buffer.
    recv_buffer: Vec<u8>,
    /// Events that wait for [`Self::recv`], in the order in which they happened.
    events: VecDeque<Event>,
    /// Encoded datagrams that wait for the socket.
    datagrams: VecDeque<(SocketAddr, Vec<u8>)>,
}

impl Host {
    /// Create a host on a new UDP socket bound to `address`. A client that only connects can bind
    /// port 0, such as `[::]:0` or `0.0.0.0:0`.
    pub fn bind(address: SocketAddr, config: HostConfig) -> Result<Self, Error> {
        Self::with_socket(EnetSocket::bind(address)?, config)
    }

    /// Create a host on an existing socket, such as a socket of a userspace network stack.
    ///
    /// The socket is used as it is: the host sets none of the options that [`Host::bind`] sets
    /// (buffer sizes, address reuse, broadcast).
    pub fn from_socket(socket: Arc<dyn UdpSocketImpl>, config: HostConfig) -> Result<Self, Error> {
        Self::with_socket(EnetSocket::from_socket(socket), config)
    }

    fn with_socket(socket: EnetSocket, config: HostConfig) -> Result<Self, Error> {
        let peer_count = config.peer_count;
        if peer_count == 0 || peer_count > protocol::PROTOCOL_MAXIMUM_PEER_ID {
            return Err(Error::Protocol(format!(
                "peer count must be between 1 and {}",
                protocol::PROTOCOL_MAXIMUM_PEER_ID
            )));
        }

        let channel_limit = config.channel_limit.clamp(
            protocol::PROTOCOL_MINIMUM_CHANNEL_COUNT,
            protocol::PROTOCOL_MAXIMUM_CHANNEL_COUNT,
        );

        let local_addr = socket.local_addr()?;
        tracing::info!(%local_addr, peer_count, channel_limit, "ENet host created");

        let dummy_addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
        let mut peers = Vec::with_capacity(peer_count);
        for i in 0..peer_count {
            let id = PeerId {
                index: i as u16,
                generation: 0,
            };
            peers.push(Peer::new(id, dummy_addr));
        }

        let epoch = Instant::now();
        let random_seed = rand_seed();

        Ok(Self {
            socket,
            intercept: config.intercept,
            peers,
            channel_limit,
            incoming_bandwidth: config.incoming_bandwidth,
            outgoing_bandwidth: config.outgoing_bandwidth,
            mtu: HOST_DEFAULT_MTU,
            random_seed,
            service_time: 0,
            epoch,
            bandwidth_throttle_epoch: 0,
            recalculate_bandwidth_limits: false,
            compressor: None,
            maximum_packet_size: HOST_DEFAULT_MAXIMUM_PACKET_SIZE,
            maximum_waiting_data: HOST_DEFAULT_MAXIMUM_WAITING_DATA,
            duplicate_peers: protocol::PROTOCOL_MAXIMUM_PEER_ID,
            recv_buffer: vec![0u8; protocol::PROTOCOL_MAXIMUM_MTU as usize],
            events: VecDeque::new(),
            datagrams: VecDeque::new(),
        })
    }

    /// Get the current ENet time in milliseconds.
    fn enet_time(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }

    /// Generate a random u32.
    ///
    /// Uses a simple xorshift PRNG matching the original C ENet implementation.
    /// **Not cryptographically secure** — this is only used for protocol-level
    /// identifiers (connect IDs, session IDs) and is not suitable for security purposes.
    fn random(&mut self) -> u32 {
        // Simple xorshift for enet compatibility.
        self.random_seed = self.random_seed.wrapping_add(0x6D2B79F5);
        let mut t = self.random_seed;
        t ^= t << 15;
        t ^= t >> 12;
        t ^= t << 2;
        self.random_seed = t;
        t
    }

    /// Get the local address.
    pub fn local_addr(&self) -> Result<SocketAddr, Error> {
        self.socket.local_addr()
    }

    /// Set a packet compressor.
    pub fn set_compressor(&mut self, compressor: Option<Box<dyn Compressor>>) {
        self.compressor = compressor;
    }

    /// Set bandwidth limits.
    pub fn set_bandwidth_limit(&mut self, incoming: u32, outgoing: u32) {
        self.incoming_bandwidth = incoming;
        self.outgoing_bandwidth = outgoing;
        self.recalculate_bandwidth_limits = true;
    }

    /// Set channel limit for new connections.
    pub fn set_channel_limit(&mut self, limit: usize) {
        self.channel_limit = limit.clamp(
            protocol::PROTOCOL_MINIMUM_CHANNEL_COUNT,
            protocol::PROTOCOL_MAXIMUM_CHANNEL_COUNT,
        );
    }

    /// Send a datagram that is not ENet's from the host's socket, such as an answer to an
    /// [`Event::Intercepted`] datagram.
    pub async fn send_to(&mut self, data: &[u8], address: SocketAddr) -> Result<usize, Error> {
        self.socket.send_to(data, address).await
    }

    /// Access a peer by ID. None once its connection ended.
    pub fn peer(&self, id: PeerId) -> Option<&Peer> {
        let peer = self.peers.get(usize::from(id.index));
        peer.filter(|peer| peer.id == id && peer.is_known())
    }

    /// Access a peer mutably by ID. None once its connection ended.
    pub fn peer_mut(&mut self, id: PeerId) -> Option<&mut Peer> {
        let peer = self.peers.get_mut(usize::from(id.index));
        peer.filter(|peer| peer.id == id && peer.is_known())
    }

    /// Iterate over the peers that are connected, or about to be.
    pub fn peers(&self) -> impl Iterator<Item = &Peer> {
        self.peers.iter().filter(|peer| peer.is_known())
    }

    /// Initiate a connection to a remote address. [`Event::Connect`] tells when it is ready.
    pub fn connect(
        &mut self,
        address: SocketAddr,
        channel_count: usize,
        data: u32,
    ) -> Result<PeerId, Error> {
        let channel_count =
            channel_count.clamp(protocol::PROTOCOL_MINIMUM_CHANNEL_COUNT, self.channel_limit);

        // Find a free peer slot.
        let peer_idx = self
            .peers
            .iter()
            .position(|p| p.state == State::Disconnected)
            .ok_or(Error::NoAvailablePeers)?;

        let connect_id = self.random();
        let peer = &mut self.peers[peer_idx];
        peer.address = address;
        peer.setup_channels(channel_count);
        peer.state = State::Connecting;
        peer.connect_id = connect_id;
        peer.mtu = self.mtu;
        peer.window_size = protocol::PROTOCOL_MAXIMUM_WINDOW_SIZE;

        // Set session IDs to 0xFF to indicate "unset" for the connect request.
        peer.incoming_session_id = 0xFF;
        peer.outgoing_session_id = 0xFF;

        let outgoing_peer_id = peer.incoming_peer_id;
        peer.outgoing_reliable_sequence_number = 0;

        let header = CommandHeader {
            command: protocol::COMMAND_CONNECT | COMMAND_FLAG_ACKNOWLEDGE,
            channel_id: 0xFF,
            reliable_sequence_number: 0,
        };
        let command = Command::Connect {
            outgoing_peer_id,
            incoming_session_id: peer.incoming_session_id,
            outgoing_session_id: peer.outgoing_session_id,
            mtu: peer.mtu,
            window_size: peer.window_size,
            channel_count: channel_count as u32,
            incoming_bandwidth: self.incoming_bandwidth,
            outgoing_bandwidth: self.outgoing_bandwidth,
            packet_throttle_interval: peer.packet_throttle_interval,
            packet_throttle_acceleration: peer.packet_throttle_acceleration,
            packet_throttle_deceleration: peer.packet_throttle_deceleration,
            connect_id: peer.connect_id,
            data,
        };

        peer.queue_outgoing_command(header, command, 0);

        tracing::info!(peer_id = %peer.id, %address, "connecting to peer");
        Ok(peer.id)
    }

    /// Queue a packet for all connected peers on the given channel. A peer that cannot take it does
    /// not keep the others from getting it; the first such error is returned.
    pub fn broadcast(&mut self, channel_id: u8, packet: Packet) -> Result<(), Error> {
        let mut result = Ok(());
        for peer in &mut self.peers {
            if peer.state == State::Connected {
                result = result.and(peer.send(channel_id, packet.clone()));
            }
        }
        result
    }

    /// End a connection. Packets can no longer be sent, and [`Event::Disconnect`] tells when the
    /// remote host confirmed it, unless the connection was not ready yet. Does nothing when the
    /// connection already ended.
    pub fn disconnect(&mut self, id: PeerId, data: u32) {
        if let Some(peer) = self.peer_mut(id) {
            peer.disconnect(data);
        }
    }

    /// End a connection like [`Self::disconnect`], once the remote host has all queued packets.
    pub fn disconnect_later(&mut self, id: PeerId, data: u32) {
        if let Some(peer) = self.peer_mut(id) {
            peer.disconnect_later(data);
        }
    }

    /// End a connection at once. The remote host is told without a confirmation, and no more
    /// events come from this peer, not even [`Event::Disconnect`].
    pub fn disconnect_now(&mut self, id: PeerId, data: u32) {
        let Some(peer) = self.peer_mut(id) else {
            return;
        };
        peer.clear_queues();
        peer.queue_disconnect(protocol::COMMAND_FLAG_UNSEQUENCED, data);
        peer.state = State::Zombie;
        self.collect_outgoing_commands(usize::from(id.index));
        self.events.retain(|event| match event {
            Event::Connect { peer_id, .. }
            | Event::Disconnect { peer_id, .. }
            | Event::Receive { peer_id, .. } => *peer_id != id,
            Event::Intercepted { .. } => true,
        });
    }

    /// Send all queued packets now, without waiting for events. [`Self::recv`] does this too, so
    /// this is only needed before the host is dropped.
    ///
    /// This is cancel safe, as [`Self::recv`] is.
    pub async fn flush(&mut self) {
        self.service_time = self.enet_time();
        self.collect_all_outgoing_commands();
        self.send_datagrams().await;
    }

    /// Send what is queued, and wait for the next event. Meanwhile the host does all that its
    /// connections need: it confirms what it receives, sends lost packets again, and notices peers
    /// that no longer answer.
    ///
    /// An error means that the socket no longer receives. A datagram that cannot be sent is not an
    /// error, but a lost datagram.
    ///
    /// # Cancel safety
    ///
    /// This method is cancel safe. When it is used in a [`tokio::select!`] and another branch
    /// completes first, no event and no queued packet is lost.
    pub async fn recv(&mut self) -> Result<Event, Error> {
        loop {
            self.service_time = self.enet_time();
            self.bandwidth_throttle();
            self.check_timeouts();
            self.collect_all_outgoing_commands();
            self.send_datagrams().await;

            if let Some(event) = self.events.pop_front() {
                return Ok(event);
            }

            let received = self.socket.recv_from(&mut self.recv_buffer);
            let received = match next_deadline(&self.peers, self.service_time) {
                Some(wait) => match tokio::time::timeout(wait, received).await {
                    Ok(received) => received,
                    Err(_) => continue,
                },
                None => received.await,
            };
            match received {
                Ok((len, address)) => self.handle_datagram(len, address),
                // These report on a datagram sent earlier, and not on the socket.
                Err(Error::Io(error))
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionRefused
                            | ErrorKind::ConnectionReset
                            | ErrorKind::ConnectionAborted
                    ) =>
                {
                    tracing::debug!(%error, "transient socket error, ignoring");
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Handle a datagram in the receive buffer.
    fn handle_datagram(&mut self, len: usize, address: SocketAddr) {
        let data = &self.recv_buffer[..len];
        if self.intercept.is_some_and(|intercept| intercept(data)) {
            let data = data.to_vec();
            self.events.push_back(Event::Intercepted { address, data });
            return;
        }
        self.service_time = self.enet_time();
        self.handle_incoming_packet(len, address);
    }

    /// Process an incoming UDP packet.
    fn handle_incoming_packet(&mut self, received_len: usize, addr: SocketAddr) {
        if received_len < 2 {
            return;
        }

        // Peek at the header to check the compressed flag before full decode.
        let peer_id_field = u16::from_be_bytes([self.recv_buffer[0], self.recv_buffer[1]]);
        let compressed = peer_id_field & protocol::HEADER_FLAG_COMPRESSED != 0;

        let decode_data;
        let data = if compressed {
            if let Some(ref compressor) = self.compressor {
                // Determine header size from whether SENT_TIME flag is set.
                let has_sent_time = peer_id_field & protocol::HEADER_FLAG_SENT_TIME != 0;
                let header_len = if has_sent_time { 4 } else { 2 };
                if received_len < header_len {
                    return;
                }
                let mut decompressed = vec![0u8; protocol::PROTOCOL_MAXIMUM_MTU as usize];
                match compressor.decompress(
                    &self.recv_buffer[header_len..received_len],
                    &mut decompressed,
                ) {
                    Some(len) => {
                        // Reconstruct: original header (with compressed flag cleared) +
                        // decompressed body.
                        let clean_header = peer_id_field & !protocol::HEADER_FLAG_COMPRESSED;
                        let mut buf = Vec::with_capacity(header_len + len);
                        buf.extend_from_slice(&clean_header.to_be_bytes());
                        if header_len == 4 {
                            buf.extend_from_slice(&self.recv_buffer[2..4]);
                        }
                        buf.extend_from_slice(&decompressed[..len]);
                        decode_data = buf;
                        &decode_data
                    }
                    None => {
                        tracing::warn!(%addr, "failed to decompress incoming packet");
                        return;
                    }
                }
            } else {
                tracing::warn!(%addr, "received compressed packet but no compressor configured");
                return;
            }
        } else {
            &self.recv_buffer[..received_len]
        };

        let (protocol_header, commands) = match codec::decode_packet(data) {
            Ok(result) => result,
            Err(e) => {
                tracing::warn!(error = %e, %addr, "failed to decode incoming packet");
                return;
            }
        };

        // Find the peer this packet is for.
        let peer_id_raw = protocol_header.peer_id;

        // peer_id matching PROTOCOL_MAXIMUM_PEER_ID is a special "no peer" value used for connect requests.
        let peer_idx = if peer_id_raw == protocol::PROTOCOL_MAXIMUM_PEER_ID as u16 {
            None
        } else {
            let idx = peer_id_raw as usize;
            if idx < self.peers.len() {
                Some(idx)
            } else {
                tracing::warn!(peer_id = idx, "received packet for invalid peer");
                return;
            }
        };

        // Validate session ID if we have a peer.
        if let Some(idx) = peer_idx {
            let peer = &self.peers[idx];
            if matches!(peer.state, State::Disconnected | State::Zombie) {
                return;
            }

            // Check session ID matches (if peer has been connected).
            if peer.outgoing_session_id != 0xFF
                && protocol_header.session_id != peer.outgoing_session_id
            {
                tracing::trace!(
                    expected = peer.outgoing_session_id,
                    received = protocol_header.session_id,
                    "session ID mismatch, dropping packet"
                );
                return;
            }

            // Verify the source address matches the peer's address.
            if peer.address != addr {
                return;
            }
        }

        // Update sent_time for RTT calculation.
        let sent_time = protocol_header.sent_time;

        // Process each command in the packet.
        for (cmd_header, command) in commands {
            // An earlier command can have ended the connection.
            if peer_idx.is_some_and(|idx| {
                matches!(self.peers[idx].state, State::Disconnected | State::Zombie)
            }) {
                return;
            }
            self.handle_command(
                peer_idx,
                addr,
                &protocol_header,
                &cmd_header,
                command,
                sent_time,
            );
        }
    }

    /// Handle a single protocol command.
    fn handle_command(
        &mut self,
        peer_idx: Option<usize>,
        addr: SocketAddr,
        _protocol_header: &ProtocolHeader,
        cmd_header: &CommandHeader,
        command: Command,
        sent_time: Option<u16>,
    ) {
        let command_type = cmd_header.command_type();

        tracing::trace!(
            command_type,
            channel_id = cmd_header.channel_id,
            reliable_seq = cmd_header.reliable_sequence_number,
            ?peer_idx,
            "handling command"
        );

        // Commands that require acknowledgement need sent_time for RTT
        // calculation. Reject early to avoid processing and then failing to ACK.
        if cmd_header.needs_acknowledge() && sent_time.is_none() {
            tracing::warn!(
                command_type,
                "dropping ack-required command: missing sent_time in header"
            );
            return;
        }

        match command {
            Command::Acknowledge {
                received_reliable_sequence_number,
                received_sent_time,
            } => {
                if let Some(idx) = peer_idx {
                    self.handle_acknowledge(
                        idx,
                        cmd_header.channel_id,
                        received_reliable_sequence_number,
                        received_sent_time,
                    );
                }
            }
            Command::Connect { .. } => {
                self.handle_connect(addr, cmd_header, command, sent_time);
            }
            Command::VerifyConnect { .. } => {
                if let Some(idx) = peer_idx {
                    self.handle_verify_connect(idx, cmd_header, command);
                }
            }
            Command::Disconnect { data } => {
                if let Some(idx) = peer_idx {
                    self.handle_disconnect(idx, cmd_header, data);
                }
            }
            Command::Ping => {
                // Ping is just an ACK trigger; the ACK is already queued from needs_acknowledge.
            }
            Command::SendReliable {
                data_length: _,
                data,
            } => {
                if let Some(idx) = peer_idx
                    && !self.handle_send_reliable(idx, cmd_header, data)
                {
                    return;
                }
            }
            Command::SendUnreliable {
                unreliable_sequence_number,
                data_length: _,
                data,
            } => {
                if let Some(idx) = peer_idx {
                    self.handle_send_unreliable(idx, cmd_header, unreliable_sequence_number, data);
                }
            }
            Command::SendFragment {
                start_sequence_number,
                data_length: _,
                fragment_count,
                fragment_number,
                total_length,
                fragment_offset,
                data,
            } => {
                if let Some(idx) = peer_idx
                    && !self.handle_send_fragment(
                        idx,
                        cmd_header,
                        start_sequence_number,
                        fragment_count,
                        fragment_number,
                        total_length,
                        fragment_offset,
                        &data,
                    )
                {
                    return;
                }
            }
            Command::SendUnsequenced {
                unsequenced_group,
                data_length: _,
                data,
            } => {
                if let Some(idx) = peer_idx {
                    self.handle_send_unsequenced(
                        idx,
                        cmd_header.channel_id,
                        unsequenced_group,
                        data,
                    );
                }
            }
            Command::BandwidthLimit {
                incoming_bandwidth,
                outgoing_bandwidth,
            } => {
                if let Some(idx) = peer_idx {
                    self.peers[idx].incoming_bandwidth = incoming_bandwidth;
                    self.peers[idx].outgoing_bandwidth = outgoing_bandwidth;
                    self.recalculate_bandwidth_limits = true;
                }
            }
            Command::ThrottleConfigure {
                packet_throttle_interval,
                packet_throttle_acceleration,
                packet_throttle_deceleration,
            } => {
                if let Some(idx) = peer_idx {
                    self.peers[idx].packet_throttle_interval = packet_throttle_interval;
                    self.peers[idx].packet_throttle_acceleration = packet_throttle_acceleration;
                    self.peers[idx].packet_throttle_deceleration = packet_throttle_deceleration;
                }
            }
            Command::SendUnreliableFragment {
                start_sequence_number,
                data_length: _,
                fragment_count,
                fragment_number,
                total_length,
                fragment_offset,
                data,
            } => {
                if let Some(idx) = peer_idx {
                    self.handle_send_unreliable_fragment(
                        idx,
                        cmd_header,
                        start_sequence_number,
                        fragment_count,
                        fragment_number,
                        total_length,
                        fragment_offset,
                        &data,
                    );
                }
            }
        }

        // Queue acknowledgment if the command requires it.
        // sent_time is guaranteed to be Some here (validated above).
        // Before the other side confirms the connection, its packets are dropped above: without an
        // acknowledgement, it sends them again (C ENet behavior).
        if cmd_header.needs_acknowledge()
            && let Some(idx) = peer_idx
            && self.peers[idx].state != State::AcknowledgingConnect
        {
            self.peers[idx].queue_acknowledgement(
                cmd_header.channel_id,
                cmd_header.reliable_sequence_number,
                sent_time.unwrap(),
            );
        }
    }

    /// Handle an incoming Connect command (server side).
    fn handle_connect(
        &mut self,
        addr: SocketAddr,
        cmd_header: &CommandHeader,
        command: Command,
        sent_time: Option<u16>,
    ) {
        let Command::Connect {
            outgoing_peer_id,
            incoming_session_id,
            outgoing_session_id,
            mtu,
            window_size,
            channel_count,
            incoming_bandwidth,
            outgoing_bandwidth,
            packet_throttle_interval,
            packet_throttle_acceleration,
            packet_throttle_deceleration,
            connect_id,
            data,
        } = command
        else {
            return;
        };

        tracing::info!(%addr, connect_id, channel_count, "incoming connection request");

        // Check for duplicate connections — same address + connect_id means a retransmitted Connect.
        if self.peers.iter().any(|p| {
            p.state != State::Disconnected && p.address == addr && p.connect_id == connect_id
        }) {
            tracing::debug!(%addr, connect_id, "duplicate connect request, ignoring");
            return;
        }

        // Check duplicate_peers limit (connections from the same address).
        let same_addr_count = self
            .peers
            .iter()
            .filter(|p| p.state != State::Disconnected && p.address.ip() == addr.ip())
            .count();
        if same_addr_count >= self.duplicate_peers {
            tracing::warn!(%addr, same_addr_count, "duplicate peer limit reached");
            return;
        }

        // Find a free peer slot.
        let peer_idx = match self
            .peers
            .iter()
            .position(|p| p.state == State::Disconnected)
        {
            Some(idx) => idx,
            None => {
                tracing::warn!("no available peer slots for incoming connection");
                return;
            }
        };

        let channel_count = (channel_count as usize)
            .clamp(protocol::PROTOCOL_MINIMUM_CHANNEL_COUNT, self.channel_limit);
        let mtu = mtu.clamp(
            protocol::PROTOCOL_MINIMUM_MTU,
            protocol::PROTOCOL_MAXIMUM_MTU,
        );
        let window_size = window_size.clamp(
            protocol::PROTOCOL_MINIMUM_WINDOW_SIZE,
            protocol::PROTOCOL_MAXIMUM_WINDOW_SIZE,
        );

        let peer = &mut self.peers[peer_idx];
        peer.address = addr;
        peer.state = State::AcknowledgingConnect;
        peer.connect_id = connect_id;
        peer.outgoing_peer_id = outgoing_peer_id;
        peer.incoming_bandwidth = incoming_bandwidth;
        peer.outgoing_bandwidth = outgoing_bandwidth;
        peer.packet_throttle_interval = packet_throttle_interval;
        peer.packet_throttle_acceleration = packet_throttle_acceleration;
        peer.packet_throttle_deceleration = packet_throttle_deceleration;
        // MTU can only decrease from host's default, not increase (C ENet behavior).
        peer.mtu = mtu.min(self.mtu);
        peer.window_size = window_size;
        peer.event_data = data;
        peer.setup_channels(channel_count);

        // Assign session IDs — C ENet swaps incoming/outgoing.
        // The remote peer's incoming session is our outgoing session and vice versa.
        peer.outgoing_session_id = if incoming_session_id == 0xFF {
            0
        } else {
            (incoming_session_id + 1) & 0x03
        };
        peer.incoming_session_id = if outgoing_session_id == 0xFF {
            0
        } else {
            (outgoing_session_id + 1) & 0x03
        };

        // Compute window_size based on host's incoming bandwidth (C ENet behavior).
        // The server constrains the client's sending window based on bandwidth.
        if self.incoming_bandwidth != 0 {
            let bandwidth_window = (self.incoming_bandwidth / peer::WINDOW_SIZE_SCALE)
                * protocol::PROTOCOL_MINIMUM_WINDOW_SIZE;
            if bandwidth_window < peer.window_size {
                peer.window_size = bandwidth_window.clamp(
                    protocol::PROTOCOL_MINIMUM_WINDOW_SIZE,
                    protocol::PROTOCOL_MAXIMUM_WINDOW_SIZE,
                );
            }
        }

        // Send VerifyConnect.
        let verify_header = CommandHeader {
            command: protocol::COMMAND_VERIFY_CONNECT | COMMAND_FLAG_ACKNOWLEDGE,
            channel_id: 0xFF,
            reliable_sequence_number: 0,
        };
        let verify_command = Command::VerifyConnect {
            outgoing_peer_id: peer.incoming_peer_id,
            incoming_session_id: peer.incoming_session_id,
            outgoing_session_id: peer.outgoing_session_id,
            mtu: peer.mtu,
            window_size: peer.window_size,
            channel_count: channel_count as u32,
            incoming_bandwidth: self.incoming_bandwidth,
            outgoing_bandwidth: self.outgoing_bandwidth,
            packet_throttle_interval: peer.packet_throttle_interval,
            packet_throttle_acceleration: peer.packet_throttle_acceleration,
            packet_throttle_deceleration: peer.packet_throttle_deceleration,
            connect_id: peer.connect_id,
        };
        peer.queue_outgoing_command(verify_header, verify_command, 0);

        // Queue acknowledgment for the connect command.
        // sent_time is guaranteed Some for ack-required commands (validated in handle_command).
        peer.queue_acknowledgement(
            0xFF,
            cmd_header.reliable_sequence_number,
            sent_time.unwrap_or(0),
        );
    }

    /// Handle an incoming VerifyConnect command (client side).
    fn handle_verify_connect(
        &mut self,
        peer_idx: usize,
        _cmd_header: &CommandHeader,
        command: Command,
    ) {
        let peer = &mut self.peers[peer_idx];

        if peer.state != State::Connecting {
            return;
        }

        let Command::VerifyConnect {
            outgoing_peer_id,
            incoming_session_id,
            outgoing_session_id,
            mtu,
            window_size,
            channel_count,
            incoming_bandwidth,
            outgoing_bandwidth,
            packet_throttle_interval,
            packet_throttle_acceleration,
            packet_throttle_deceleration,
            connect_id,
        } = command
        else {
            return;
        };

        if connect_id != peer.connect_id {
            tracing::warn!(
                expected = peer.connect_id,
                received = connect_id,
                "connect ID mismatch"
            );
            return;
        }

        let channel_count = (channel_count as usize)
            .clamp(protocol::PROTOCOL_MINIMUM_CHANNEL_COUNT, self.channel_limit);

        // This answers the Connect command: a C ENet host does not acknowledge it separately.
        peer.sent_reliable_commands.clear();
        peer.outgoing_commands.clear();
        peer.earliest_timeout = None;

        peer.outgoing_peer_id = outgoing_peer_id;
        peer.incoming_session_id = incoming_session_id;
        peer.outgoing_session_id = outgoing_session_id;
        // MTU can only decrease, not increase (C ENet behavior).
        let clamped_mtu = mtu.clamp(
            protocol::PROTOCOL_MINIMUM_MTU,
            protocol::PROTOCOL_MAXIMUM_MTU,
        );
        if clamped_mtu < peer.mtu {
            peer.mtu = clamped_mtu;
        }
        peer.window_size = window_size.clamp(
            protocol::PROTOCOL_MINIMUM_WINDOW_SIZE,
            protocol::PROTOCOL_MAXIMUM_WINDOW_SIZE,
        );
        peer.incoming_bandwidth = incoming_bandwidth;
        peer.outgoing_bandwidth = outgoing_bandwidth;
        peer.packet_throttle_interval = packet_throttle_interval;
        peer.packet_throttle_acceleration = packet_throttle_acceleration;
        peer.packet_throttle_deceleration = packet_throttle_deceleration;

        // Channel count may have been adjusted.
        if channel_count < peer.channels.len() {
            peer.channels.truncate(channel_count);
        } else {
            while peer.channels.len() < channel_count {
                peer.channels.push(Channel::default());
            }
        }

        peer.state = State::Connected;
        tracing::info!(peer_id = %peer.id, "connected to peer");
        self.events.push_back(Event::Connect {
            peer_id: peer.id,
            data: 0,
        });
    }

    /// Handle an acknowledgement.
    fn handle_acknowledge(
        &mut self,
        peer_idx: usize,
        channel_id: u8,
        received_reliable_seq: u16,
        received_sent_time: u16,
    ) {
        let service_time = self.service_time;
        let peer = &mut self.peers[peer_idx];

        // Reconstruct the full 32-bit send time from the 16-bit wire value.
        // C ENet: receivedSentTime |= host->serviceTime & 0xFFFF0000
        let mut full_sent_time = (received_sent_time as u32) | (service_time & 0xFFFF_0000);
        // If the reconstructed time is in the future, the upper 16 bits wrapped.
        if time::time_greater(full_sent_time, service_time) {
            full_sent_time = full_sent_time.wrapping_sub(0x10000);
        }

        // Calculate round trip time.
        let rtt = time::time_difference(service_time, full_sent_time).max(1);
        peer.update_round_trip_time(rtt, service_time);

        tracing::trace!(
            peer_id = %peer.id,
            received_reliable_seq,
            rtt,
            "received acknowledgement"
        );

        // C ENet resets earliest_timeout on every acknowledgement.
        peer.earliest_timeout = None;

        // Remove the acknowledged command from sent_reliable_commands.
        // Match on both channel_id AND reliable_sequence_number (seqs are per-channel).
        let mut found = false;
        let mut acked_command_type = 0u8;
        peer.sent_reliable_commands.retain(|cmd| {
            if !found
                && cmd.header.channel_id == channel_id
                && cmd.header.reliable_sequence_number == received_reliable_seq
            {
                // Reduce reliable data in transit.
                if cmd.packet_data_len > 0 {
                    peer.reliable_data_in_transit = peer
                        .reliable_data_in_transit
                        .saturating_sub(cmd.packet_data_len as u32);
                }
                acked_command_type = cmd.header.command & 0x0F;
                found = true;
                false // remove
            } else {
                true // keep
            }
        });

        // Also search outgoing_commands for commands that were retransmitted
        // but the original ACK arrived (C ENet searches both queues).
        if !found {
            peer.outgoing_commands.retain(|cmd| {
                if !found
                    && cmd.send_attempts > 0
                    && cmd.header.channel_id == channel_id
                    && cmd.header.reliable_sequence_number == received_reliable_seq
                {
                    acked_command_type = cmd.header.command & 0x0F;
                    found = true;
                    false
                } else {
                    true
                }
            });
        }

        // Check for state transitions triggered by ACK, gated on command type.
        match peer.state {
            State::AcknowledgingConnect
                if acked_command_type == protocol::COMMAND_VERIFY_CONNECT =>
            {
                // Server received client's ACK of VerifyConnect.
                peer.state = State::Connected;
                tracing::info!(peer_id = %peer.id, "peer connected (server side)");
                self.events.push_back(Event::Connect {
                    peer_id: peer.id,
                    data: peer.event_data,
                });
            }
            State::Disconnecting if acked_command_type == protocol::COMMAND_DISCONNECT => {
                // Disconnect was acknowledged.
                self.report_disconnect(peer_idx, 0);
                self.peers[peer_idx].reset();
            }
            _ => {}
        }
    }

    /// Handle a disconnect command.
    fn handle_disconnect(&mut self, peer_idx: usize, cmd_header: &CommandHeader, data: u32) {
        self.report_disconnect(peer_idx, data);
        let peer = &mut self.peers[peer_idx];
        if cmd_header.needs_acknowledge() {
            // The acknowledgement is queued next, and frees the place once it is sent.
            peer.clear_queues();
            peer.state = State::Zombie;
        } else {
            peer.reset();
        }
    }

    /// Tell that a connection ended, when the host's user knows it.
    fn report_disconnect(&mut self, peer_idx: usize, data: u32) {
        let peer = &self.peers[peer_idx];
        if peer.is_known() {
            let peer_id = peer.id;
            self.events.push_back(Event::Disconnect { peer_id, data });
        }
    }

    /// Handle reliable data. False when it cannot be kept, and the sender has to send it again.
    fn handle_send_reliable(
        &mut self,
        peer_idx: usize,
        cmd_header: &CommandHeader,
        data: Vec<u8>,
    ) -> bool {
        let peer = &mut self.peers[peer_idx];
        if peer.state != State::Connected && peer.state != State::DisconnectLater {
            return true;
        }

        let channel_id = cmd_header.channel_id;
        if channel_id as usize >= peer.channels.len() {
            return true;
        }

        let reliable_seq = cmd_header.reliable_sequence_number;

        // Check if this is a duplicate or out-of-window.
        let channel = &mut peer.channels[channel_id as usize];
        let expected = channel.incoming_reliable_sequence_number.wrapping_add(1);

        let diff = reliable_seq.wrapping_sub(channel.incoming_reliable_sequence_number);
        if diff == 0 || diff > 0x7FFF {
            return true; // already delivered
        }
        if diff >= PEER_RELIABLE_WINDOW_SIZE {
            return false;
        }

        // Reject duplicates already in the buffer.
        if channel
            .incoming_reliable_commands
            .iter()
            .any(|c| c.reliable_sequence_number == reliable_seq)
        {
            return true;
        }

        // Simple in-order check — if the sequence number matches what we expect, dispatch.
        if reliable_seq != expected {
            // Out of order; for simplicity, queue and dispatch when the gap is filled.
            // For now, just buffer it.
            channel
                .incoming_reliable_commands
                .push_back(IncomingCommand {
                    reliable_sequence_number: reliable_seq,
                    unreliable_sequence_number: 0,
                    packet: Some(Packet::new(data, PacketMode::ReliableSequenced)),
                    fragment: None,
                    fragment_count: 0,
                });
            return true;
        }

        channel.incoming_reliable_sequence_number = reliable_seq;

        // Dispatch the packet.
        let packet = Packet::new(data, PacketMode::ReliableSequenced);
        self.queue_receive_event(peer_idx, channel_id, packet);

        // Check if any buffered commands can now be dispatched.
        self.dispatch_buffered_reliable(peer_idx, channel_id);
        true
    }

    /// Check and dispatch buffered reliable commands that are now in order.
    fn dispatch_buffered_reliable(&mut self, peer_idx: usize, channel_id: u8) {
        let peer = &mut self.peers[peer_idx];
        let channel = &mut peer.channels[channel_id as usize];

        // Collect packets to dispatch after the loop so we don't re-push into the
        // same command queue and cause an infinite loop.
        let mut to_dispatch: Vec<Packet> = Vec::new();

        loop {
            let next_expected = channel.incoming_reliable_sequence_number.wrapping_add(1);
            let pos = channel
                .incoming_reliable_commands
                .iter()
                // A packet that still misses fragments keeps the later ones waiting.
                .position(|cmd| {
                    cmd.reliable_sequence_number == next_expected && cmd.packet.is_some()
                });

            if let Some(pos) = pos {
                let cmd = channel.incoming_reliable_commands.remove(pos).unwrap();
                channel.incoming_reliable_sequence_number = cmd.reliable_sequence_number;

                // C ENet: if the command was reassembled from fragments, advance
                // the sequence number by fragment_count - 1 (each fragment used a
                // unique reliable sequence number on the wire).
                if cmd.fragment_count > 1 {
                    channel.incoming_reliable_sequence_number = channel
                        .incoming_reliable_sequence_number
                        .wrapping_add((cmd.fragment_count - 1) as u16);
                }

                if let Some(packet) = cmd.packet {
                    to_dispatch.push(packet);
                }
            } else {
                break;
            }
        }

        for packet in to_dispatch {
            self.queue_receive_event(peer_idx, channel_id, packet);
        }
    }

    /// Handle unreliable data.
    fn handle_send_unreliable(
        &mut self,
        peer_idx: usize,
        cmd_header: &CommandHeader,
        unreliable_seq: u16,
        data: Vec<u8>,
    ) {
        let peer = &mut self.peers[peer_idx];
        if peer.state != State::Connected && peer.state != State::DisconnectLater {
            return;
        }

        let channel_id = cmd_header.channel_id;
        if channel_id as usize >= peer.channels.len() {
            return;
        }

        let channel = &mut peer.channels[channel_id as usize];

        // Drop packets that are older than what we've already received.
        let reliable_seq = cmd_header.reliable_sequence_number;
        if !channel.accepts_unreliable(reliable_seq, unreliable_seq) {
            return;
        }

        channel.incoming_unreliable_order = (reliable_seq, unreliable_seq);

        let packet = Packet::new(data, PacketMode::UnreliableSequenced);
        self.queue_receive_event(peer_idx, channel_id, packet);
    }

    /// Handle fragment (reliable). False when it cannot be kept, and the sender has to send it
    /// again.
    #[allow(clippy::too_many_arguments)]
    fn handle_send_fragment(
        &mut self,
        peer_idx: usize,
        cmd_header: &CommandHeader,
        start_seq: u16,
        fragment_count: u32,
        fragment_number: u32,
        total_length: u32,
        fragment_offset: u32,
        data: &[u8],
    ) -> bool {
        let peer = &mut self.peers[peer_idx];
        if peer.state != State::Connected && peer.state != State::DisconnectLater {
            return true;
        }

        let channel_id = cmd_header.channel_id;
        if channel_id as usize >= peer.channels.len() {
            return true;
        }

        if fragment_count == 0
            || fragment_count > protocol::PROTOCOL_MAXIMUM_FRAGMENT_COUNT
            || fragment_number >= fragment_count
            || total_length as usize > self.maximum_packet_size
            || fragment_offset >= total_length
            || data.len() > (total_length - fragment_offset) as usize
        {
            return true;
        }

        let channel = &mut peer.channels[channel_id as usize];

        // Reject fragments with a start_seq that is behind what we've already
        // delivered (duplicate/stale) or too far ahead (outside the 16-bit
        // half-window). This prevents a remote peer from exhausting memory by
        // opening many reassembly buffers with arbitrary sequence numbers.
        let diff = start_seq.wrapping_sub(channel.incoming_reliable_sequence_number);
        if diff == 0 || diff > 0x7FFF {
            return true; // already delivered or stale
        }

        // Find or create the incoming fragment command.
        let existing_pos = channel
            .incoming_reliable_commands
            .iter()
            .position(|cmd| cmd.reliable_sequence_number == start_seq);

        let cmd_idx = if let Some(pos) = existing_pos {
            let Some(frag) = &channel.incoming_reliable_commands[pos].fragment else {
                return true; // the whole packet already waits for an earlier one
            };
            // Validate consistency: fragment_count and total_length must match.
            if frag.fragment_count != fragment_count || frag.total_length != total_length {
                return true;
            }
            pos
        } else {
            // Cap concurrent fragment reassemblies to prevent memory exhaustion.
            const MAX_CONCURRENT_REASSEMBLIES: usize = 32;
            let active = channel
                .incoming_reliable_commands
                .iter()
                .filter(|cmd| cmd.fragment.is_some())
                .count();
            if active >= MAX_CONCURRENT_REASSEMBLIES {
                return false;
            }

            // Create new fragment reassembly state.
            let bitmap_size = fragment_count.div_ceil(32) as usize;
            channel
                .incoming_reliable_commands
                .push_back(IncomingCommand {
                    reliable_sequence_number: start_seq,
                    unreliable_sequence_number: 0,
                    packet: None,
                    fragment: Some(IncomingFragment {
                        fragment_count,
                        fragments_remaining: fragment_count,
                        fragment_bitmap: vec![0u32; bitmap_size],
                        data: vec![0u8; total_length as usize],
                        total_length,
                        reliable_sequence_number: start_seq,
                        created_at: self.service_time,
                    }),
                    fragment_count: 0,
                });
            channel.incoming_reliable_commands.len() - 1
        };

        let cmd = &mut channel.incoming_reliable_commands[cmd_idx];
        let fragment = cmd.fragment.as_mut().unwrap();

        // Check if this fragment was already received.
        let bitmap_idx = (fragment_number / 32) as usize;
        let bit_mask = 1u32 << (fragment_number % 32);
        if fragment.fragment_bitmap[bitmap_idx] & bit_mask != 0 {
            return true; // duplicate
        }

        // Mark fragment as received.
        fragment.fragment_bitmap[bitmap_idx] |= bit_mask;
        fragment.fragments_remaining -= 1;

        // Copy fragment data.
        let start = fragment_offset as usize;
        let end = start + data.len();
        fragment.data[start..end].copy_from_slice(data);

        // Check if we have all fragments.
        if fragment.fragments_remaining == 0 {
            let reassembled_data = std::mem::take(&mut fragment.data);
            let seq = fragment.reliable_sequence_number;
            let frag_count = fragment.fragment_count;

            // Remove the fragment entry.
            channel.incoming_reliable_commands.remove(cmd_idx);

            // Queue the reassembled packet as a regular incoming reliable command so
            // that dispatch_buffered_reliable can deliver it in-order along with any
            // other buffered commands.
            channel
                .incoming_reliable_commands
                .push_back(IncomingCommand {
                    reliable_sequence_number: seq,
                    unreliable_sequence_number: 0,
                    packet: Some(Packet::new(reassembled_data, PacketMode::ReliableSequenced)),
                    fragment: None,
                    fragment_count: frag_count,
                });

            // Dispatch any in-order commands starting from the current sequence.
            self.dispatch_buffered_reliable(peer_idx, channel_id);
        }

        true
    }

    /// Handle unreliable fragment.
    #[allow(clippy::too_many_arguments)]
    fn handle_send_unreliable_fragment(
        &mut self,
        peer_idx: usize,
        cmd_header: &CommandHeader,
        start_seq: u16,
        fragment_count: u32,
        fragment_number: u32,
        total_length: u32,
        fragment_offset: u32,
        data: &[u8],
    ) {
        // Similar to reliable fragment but uses unreliable commands queue.
        let peer = &mut self.peers[peer_idx];
        if peer.state != State::Connected && peer.state != State::DisconnectLater {
            return;
        }

        let channel_id = cmd_header.channel_id;
        if channel_id as usize >= peer.channels.len() {
            return;
        }

        if fragment_count == 0
            || fragment_count > protocol::PROTOCOL_MAXIMUM_FRAGMENT_COUNT
            || fragment_number >= fragment_count
            || total_length as usize > self.maximum_packet_size
            || fragment_offset >= total_length
            || data.len() > (total_length - fragment_offset) as usize
        {
            return;
        }

        let channel = &mut peer.channels[channel_id as usize];

        // Drop fragments for packets older than the most recent unreliable
        // sequence we've seen, matching the age check in handle_send_unreliable.
        let order = (cmd_header.reliable_sequence_number, start_seq);
        if !channel.accepts_unreliable(order.0, order.1) {
            return;
        }

        let existing_pos = channel
            .incoming_unreliable_commands
            .iter()
            .position(|cmd| cmd.unreliable_order() == order);

        let cmd_idx = if let Some(pos) = existing_pos {
            // Validate consistency: fragment_count and total_length must match.
            let frag = channel.incoming_unreliable_commands[pos]
                .fragment
                .as_ref()
                .unwrap();
            if frag.fragment_count != fragment_count || frag.total_length != total_length {
                return;
            }
            pos
        } else {
            // Remove stale incomplete unreliable fragment entries with older
            // sequence numbers — they will never complete.
            channel
                .incoming_unreliable_commands
                .retain(|cmd| !is_newer(order, cmd.unreliable_order()));

            // Cap concurrent fragment reassemblies to prevent memory exhaustion.
            const MAX_CONCURRENT_REASSEMBLIES: usize = 32;
            let active = channel
                .incoming_unreliable_commands
                .iter()
                .filter(|cmd| cmd.fragment.is_some())
                .count();
            if active >= MAX_CONCURRENT_REASSEMBLIES {
                return;
            }

            let bitmap_size = fragment_count.div_ceil(32) as usize;
            channel
                .incoming_unreliable_commands
                .push_back(IncomingCommand {
                    reliable_sequence_number: order.0,
                    unreliable_sequence_number: start_seq,
                    packet: None,
                    fragment: Some(IncomingFragment {
                        fragment_count,
                        fragments_remaining: fragment_count,
                        fragment_bitmap: vec![0u32; bitmap_size],
                        data: vec![0u8; total_length as usize],
                        total_length,
                        reliable_sequence_number: start_seq,
                        created_at: self.service_time,
                    }),
                    fragment_count: 0,
                });
            channel.incoming_unreliable_commands.len() - 1
        };

        let cmd = &mut channel.incoming_unreliable_commands[cmd_idx];
        let fragment = cmd.fragment.as_mut().unwrap();

        let bitmap_idx = (fragment_number / 32) as usize;
        let bit_mask = 1u32 << (fragment_number % 32);
        if fragment.fragment_bitmap[bitmap_idx] & bit_mask != 0 {
            return;
        }

        fragment.fragment_bitmap[bitmap_idx] |= bit_mask;
        fragment.fragments_remaining -= 1;

        let start = fragment_offset as usize;
        let end = start + data.len();
        fragment.data[start..end].copy_from_slice(data);

        if fragment.fragments_remaining == 0 {
            let reassembled_data = std::mem::take(&mut fragment.data);
            channel.incoming_unreliable_commands.remove(cmd_idx);
            channel.incoming_unreliable_order = order;

            let packet = Packet::new(reassembled_data, PacketMode::UnreliableFragment);
            self.queue_receive_event(peer_idx, channel_id, packet);
        }
    }

    /// Handle unsequenced data.
    fn handle_send_unsequenced(
        &mut self,
        peer_idx: usize,
        channel_id: u8,
        unsequenced_group: u16,
        data: Vec<u8>,
    ) {
        let peer = &mut self.peers[peer_idx];
        if peer.state != State::Connected && peer.state != State::DisconnectLater {
            return;
        }

        if usize::from(channel_id) >= peer.channels.len() {
            return;
        }

        // Remember the groups of the newest window, to drop duplicates. A group ahead of it moves
        // the window; one too far ahead is an old one, from before it.
        let window = peer::UNSEQUENCED_WINDOW_SIZE as u16;
        let index = unsequenced_group % window;
        let ahead = unsequenced_group.wrapping_sub(peer.incoming_unsequenced_group);
        if ahead >= peer::FREE_UNSEQUENCED_WINDOWS * window {
            return;
        }
        if ahead >= window {
            peer.incoming_unsequenced_group = unsequenced_group - index;
            peer.unsequenced_window = [0; peer::UNSEQUENCED_WINDOW_SIZE / 32];
        }

        let word = &mut peer.unsequenced_window[usize::from(index / 32)];
        let bit = 1u32 << (index % 32);
        if *word & bit != 0 {
            return; // duplicate
        }
        *word |= bit;

        let packet = Packet::new(data, PacketMode::Unsequenced);
        self.queue_receive_event(peer_idx, channel_id, packet);
    }

    /// Queue a receive event.
    fn queue_receive_event(&mut self, peer_idx: usize, channel_id: u8, packet: Packet) {
        self.events.push_back(Event::Receive {
            peer_id: self.peers[peer_idx].id,
            channel_id,
            packet,
        });
    }

    /// Bandwidth throttle: adjusts peer window sizes and packet throttle based on
    /// measured bandwidth usage. Simplified version of C ENet's enet_host_bandwidth_throttle.
    fn bandwidth_throttle(&mut self) {
        let time_current = self.service_time;
        let elapsed = time::time_difference(time_current, self.bandwidth_throttle_epoch);
        if elapsed < HOST_BANDWIDTH_THROTTLE_INTERVAL {
            return;
        }
        self.bandwidth_throttle_epoch = time_current;

        let connected = self.peers.iter().filter(|p| p.state == State::Connected);
        let connected = connected.count() as u64;
        if connected == 0 {
            return;
        }

        let data_total = u64::from(self.outgoing_bandwidth) * u64::from(elapsed) / 1000;
        if data_total == 0 && self.outgoing_bandwidth != 0 {
            return;
        }

        // If outgoing bandwidth is limited, adjust peer windows.
        if self.outgoing_bandwidth != 0 {
            let bandwidth_per_peer = data_total / connected;
            let bandwidth_per_peer = std::cmp::max(bandwidth_per_peer, 1);

            for peer in &mut self.peers {
                if peer.state != State::Connected {
                    continue;
                }

                // Adjust window_size based on available bandwidth.
                let window_bytes = bandwidth_per_peer * u64::from(peer::WINDOW_SIZE_SCALE)
                    / u64::from(peer.packet_throttle.max(1));
                peer.window_size = window_bytes.clamp(
                    protocol::PROTOCOL_MINIMUM_WINDOW_SIZE.into(),
                    protocol::PROTOCOL_MAXIMUM_WINDOW_SIZE.into(),
                ) as u32;
            }
        }

        // Reset data totals for the next interval.
        for peer in &mut self.peers {
            if peer.state != State::Connected {
                continue;
            }
            peer.outgoing_data_total = 0;
            peer.incoming_data_total = 0;
        }
    }

    /// Check for peer timeouts, send pings.
    fn check_timeouts(&mut self) {
        let service_time = self.service_time;

        for i in 0..self.peers.len() {
            let peer = &self.peers[i];
            if peer.state == State::Disconnected || peer.state == State::Zombie {
                continue;
            }

            // Check if peer needs a ping. Commands in flight already test the connection.
            if ping_due(peer, service_time) == Some(0) {
                let peer = &mut self.peers[i];
                let header = CommandHeader {
                    command: protocol::COMMAND_PING | COMMAND_FLAG_ACKNOWLEDGE,
                    channel_id: 0xFF,
                    reliable_sequence_number: 0,
                };
                peer.queue_outgoing_command(header, Command::Ping, 0);
            }

            // Send reliable commands again that were not acknowledged in time.
            let peer = &mut self.peers[i];
            let mut resend = Vec::new();
            let mut timed_out = false;
            let mut index = 0;
            while let Some(cmd) = peer.sent_reliable_commands.get(index) {
                if time::time_difference(service_time, cmd.sent_time) < cmd.round_trip_timeout {
                    index += 1;
                    continue;
                }
                let earliest = match peer.earliest_timeout {
                    Some(at) if !time::time_less(cmd.sent_time, at) => at,
                    _ => cmd.sent_time,
                };
                peer.earliest_timeout = Some(earliest);

                let waited = time::time_difference(service_time, earliest);
                let backoff = 1u32 << (cmd.send_attempts - 1).min(31);
                if waited >= peer.timeout_maximum
                    || (backoff >= peer.timeout_limit && waited >= peer.timeout_minimum)
                {
                    tracing::warn!(peer_id = %peer.id, waited_ms = waited, "peer timed out");
                    timed_out = true;
                    break;
                }

                let mut cmd = peer.sent_reliable_commands.remove(index).unwrap();
                peer.reliable_data_in_transit = peer
                    .reliable_data_in_transit
                    .saturating_sub(cmd.packet_data_len as u32);
                // C ENet doubles the wait without a limit. With one, the connection goes on soon
                // after an outage.
                cmd.round_trip_timeout =
                    (cmd.round_trip_timeout * 2).min(cmd.round_trip_timeout.max(MAXIMUM_BACKOFF));
                resend.push(cmd);
            }
            if timed_out {
                self.report_disconnect(i, 0);
                self.peers[i].reset();
                continue;
            }
            if !resend.is_empty() {
                tracing::debug!(peer_id = %peer.id, count = resend.len(), "resending commands");
            }
            for cmd in resend.into_iter().rev() {
                peer.outgoing_commands.push_front(cmd);
            }

            // Expire incomplete unreliable fragment reassembly entries that have
            // been pending for too long (30 seconds, matching ENet's default
            // timeout_maximum). Reliable fragments don't need this since they
            // are retransmitted.
            const UNRELIABLE_FRAGMENT_TIMEOUT: u32 = 30_000;
            let peer = &mut self.peers[i];
            for channel in &mut peer.channels {
                channel.incoming_unreliable_commands.retain(|cmd| {
                    if let Some(ref frag) = cmd.fragment {
                        time::time_difference(service_time, frag.created_at)
                            < UNRELIABLE_FRAGMENT_TIMEOUT
                    } else {
                        true
                    }
                });
            }

            // Check for disconnect_later: if no more outgoing commands, disconnect.
            let peer = &self.peers[i];
            if peer.state == State::DisconnectLater && !peer.has_outgoing_commands() {
                let data = peer.event_data;
                self.peers[i].disconnect(data);
            }
        }
    }

    /// Encode the queued commands of all peers.
    fn collect_all_outgoing_commands(&mut self) {
        for peer_idx in 0..self.peers.len() {
            self.collect_outgoing_commands(peer_idx);
        }
    }

    /// Encode the queued commands of a peer, batching multiple commands into a single UDP datagram
    /// (up to the peer's MTU) like C ENet.
    fn collect_outgoing_commands(&mut self, peer_idx: usize) {
        let service_time = self.service_time;
        {
            let peer = &self.peers[peer_idx];
            if peer.state == State::Disconnected {
                return;
            }

            let mtu = peer.mtu as usize;
            let mut has_sent_time = false;
            let mut commands: Vec<(CommandHeader, Command)> = Vec::new();
            let mut current_size: usize = 0; // tracks body size (commands only)

            // Helper: compute the protocol header size for the current batch.
            let header_size = |has_sent_time: bool| -> usize { if has_sent_time { 4 } else { 2 } };

            // Collect all acknowledgements.
            while !self.peers[peer_idx].acknowledgements.is_empty() {
                let ack = self.peers[peer_idx].acknowledgements.pop_front().unwrap();
                let cmd_header = CommandHeader {
                    command: protocol::COMMAND_ACKNOWLEDGE,
                    channel_id: ack.channel_id,
                    reliable_sequence_number: 0,
                };
                let command = Command::Acknowledge {
                    received_reliable_sequence_number: ack.reliable_sequence_number,
                    received_sent_time: ack.sent_time,
                };

                let cmd_size = protocol::COMMAND_SIZES[protocol::COMMAND_ACKNOWLEDGE as usize];

                // Flush if adding this ACK would exceed what a datagram can hold.
                if commands.len() == protocol::PROTOCOL_MAXIMUM_PACKET_COMMANDS
                    || header_size(true) + current_size + cmd_size > mtu
                {
                    let protocol_header = ProtocolHeader {
                        peer_id: self.peers[peer_idx].outgoing_peer_id,
                        session_id: self.peers[peer_idx].outgoing_session_id,
                        compressed: false,
                        sent_time: if has_sent_time {
                            Some(service_time as u16)
                        } else {
                            None
                        },
                    };
                    let packet_data = codec::encode_packet(&protocol_header, &commands);
                    self.queue_datagram(peer_idx, packet_data);
                    commands.clear();
                    current_size = 0;
                }

                has_sent_time = true;
                current_size += cmd_size;
                commands.push((cmd_header, command));
            }

            // Collect outgoing commands.
            while !self.peers[peer_idx].outgoing_commands.is_empty() {
                let cmd = self.peers[peer_idx].outgoing_commands.front().unwrap();

                let needs_ack = cmd.header.needs_acknowledge();

                // Flow control: don't send more reliable data if the window is full.
                if needs_ack
                    && cmd.packet_data_len > 0
                    && self.peers[peer_idx].reliable_data_in_transit
                        >= self.peers[peer_idx].window_size
                {
                    break;
                }
                // The receiver cannot keep what is too far ahead of a lost command.
                if needs_ack
                    && cmd.send_attempts == 0
                    && self.peers[peer_idx]
                        .sent_reliable_commands
                        .iter()
                        .any(|sent| {
                            sent.header.channel_id == cmd.header.channel_id
                                && cmd
                                    .header
                                    .reliable_sequence_number
                                    .wrapping_sub(sent.header.reliable_sequence_number)
                                    >= PEER_RELIABLE_WINDOW_SIZE
                        })
                {
                    break;
                }

                // Packet throttle: drop unreliable commands under congestion.
                // C ENet only increments throttle counter for the first fragment of a packet
                // (fragment_offset == 0 and has packet data).
                if !needs_ack && cmd.packet_data_len > 0 && cmd.fragment_offset == 0 {
                    self.peers[peer_idx].packet_throttle_counter = self.peers[peer_idx]
                        .packet_throttle_counter
                        .wrapping_add(peer::PACKET_THROTTLE_COUNTER)
                        % peer::PACKET_THROTTLE_SCALE;
                    if self.peers[peer_idx].packet_throttle_counter
                        > self.peers[peer_idx].packet_throttle
                    {
                        // Drop the entire fragment group (all commands with same sequence).
                        let dropped = self.peers[peer_idx].outgoing_commands.pop_front().unwrap();
                        let rel_seq = dropped.header.reliable_sequence_number;
                        let unrel_seq = dropped.unreliable_sequence_number;
                        while let Some(front) = self.peers[peer_idx].outgoing_commands.front() {
                            if front.header.reliable_sequence_number == rel_seq
                                && front.unreliable_sequence_number == unrel_seq
                            {
                                self.peers[peer_idx].outgoing_commands.pop_front();
                            } else {
                                break;
                            }
                        }
                        continue;
                    }
                }

                let mut cmd = self.peers[peer_idx].outgoing_commands.pop_front().unwrap();

                if needs_ack {
                    has_sent_time = true;
                }

                let cmd_type = cmd.header.command & 0x0F;
                let cmd_size = protocol::COMMAND_SIZES[cmd_type as usize] + cmd.packet_data_len;

                // Flush if adding this command would exceed what a datagram can hold.
                if !commands.is_empty()
                    && (commands.len() == protocol::PROTOCOL_MAXIMUM_PACKET_COMMANDS
                        || header_size(has_sent_time) + current_size + cmd_size > mtu)
                {
                    let protocol_header = ProtocolHeader {
                        peer_id: self.peers[peer_idx].outgoing_peer_id,
                        session_id: self.peers[peer_idx].outgoing_session_id,
                        compressed: false,
                        sent_time: if has_sent_time {
                            Some(service_time as u16)
                        } else {
                            None
                        },
                    };
                    let packet_data = codec::encode_packet(&protocol_header, &commands);
                    self.queue_datagram(peer_idx, packet_data);
                    commands.clear();
                    current_size = 0;
                    has_sent_time = needs_ack;
                }

                current_size += cmd_size;
                commands.push((cmd.header.clone(), cmd.command.clone()));

                cmd.sent_time = service_time;
                cmd.send_attempts += 1;

                if needs_ack {
                    if cmd.round_trip_timeout == 0 {
                        cmd.round_trip_timeout = self.peers[peer_idx].round_trip_time
                            + 4 * self.peers[peer_idx].round_trip_time_variance;
                    }
                    if cmd.packet_data_len > 0 {
                        self.peers[peer_idx].reliable_data_in_transit += cmd.packet_data_len as u32;
                    }
                    self.peers[peer_idx].sent_reliable_commands.push_back(cmd);
                }
            }

            // Flush remaining commands for this peer.
            if !commands.is_empty() {
                let protocol_header = ProtocolHeader {
                    peer_id: self.peers[peer_idx].outgoing_peer_id,
                    session_id: self.peers[peer_idx].outgoing_session_id,
                    compressed: false,
                    sent_time: if has_sent_time {
                        Some(service_time as u16)
                    } else {
                        None
                    },
                };
                let packet_data = codec::encode_packet(&protocol_header, &commands);
                self.queue_datagram(peer_idx, packet_data);
            }

            // The last commands of an ended connection are out.
            if self.peers[peer_idx].state == State::Zombie {
                self.peers[peer_idx].reset();
            }
        }
    }

    /// Queue a datagram for a peer's address, compressed when that makes it smaller.
    fn queue_datagram(&mut self, peer_idx: usize, data: Vec<u8>) {
        let addr = self.peers[peer_idx].address;

        let data = if let Some(ref compressor) = self.compressor {
            // Determine header size from the data.
            if data.len() >= 2 {
                let peer_id_field = u16::from_be_bytes([data[0], data[1]]);
                let has_sent_time = peer_id_field & protocol::HEADER_FLAG_SENT_TIME != 0;
                let header_len = if has_sent_time { 4 } else { 2 };
                if data.len() > header_len {
                    let mut compressed = vec![0u8; data.len()];
                    if let Some(len) = compressor.compress(&data[header_len..], &mut compressed) {
                        if header_len + len < data.len() {
                            // Compression saved space — rebuild with compressed flag.
                            let mut buf = Vec::with_capacity(header_len + len);
                            let new_header = peer_id_field | protocol::HEADER_FLAG_COMPRESSED;
                            buf.extend_from_slice(&new_header.to_be_bytes());
                            if header_len == 4 {
                                buf.extend_from_slice(&data[2..4]);
                            }
                            buf.extend_from_slice(&compressed[..len]);
                            buf
                        } else {
                            data
                        }
                    } else {
                        data
                    }
                } else {
                    data
                }
            } else {
                data
            }
        } else {
            data
        };

        self.datagrams.push_back((addr, data));
    }

    /// Send the queued datagrams. Each one leaves the queue only once it is sent, so dropping this
    /// future loses none.
    async fn send_datagrams(&mut self) {
        while let Some((address, data)) = self.datagrams.front() {
            if let Err(error) = self.socket.send_to(data, *address).await {
                tracing::debug!(%error, %address, "failed to send a datagram");
            }
            self.datagrams.pop_front();
        }
    }
}

/// In how many milliseconds a peer is due for a ping. None while there is no need for one: a command
/// that waits for its acknowledgement also tests the connection.
fn ping_due(peer: &Peer, now: u32) -> Option<u32> {
    let quiet = peer.state == State::Connected
        && peer.outgoing_commands.is_empty()
        && peer.sent_reliable_commands.is_empty();
    quiet.then(|| {
        peer.last_acknowledge_time.map_or(0, |at| {
            let elapsed = time::time_difference(now, at);
            peer.ping_interval.saturating_sub(elapsed)
        })
    })
}

/// How long the peers need nothing, unless something arrives. None when that is for ever.
fn next_deadline(peers: &[Peer], now: u32) -> Option<Duration> {
    let due = peers
        .iter()
        .filter(|peer| peer.state != State::Disconnected);
    let due = due.filter_map(|peer| {
        if peer.state == State::DisconnectLater && !peer.has_outgoing_commands() {
            return Some(0);
        }
        let resend = peer.sent_reliable_commands.iter().map(|command| {
            let elapsed = time::time_difference(now, command.sent_time);
            command.round_trip_timeout.saturating_sub(elapsed)
        });
        resend.chain(ping_due(peer, now)).min()
    });
    due.min().map(|wait| Duration::from_millis(wait.into()))
}

/// Generate a random seed.
fn rand_seed() -> u32 {
    use std::time::SystemTime;
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_throttle_never_drops_a_disconnect() {
        let address = "127.0.0.1:0".parse().unwrap();
        let mut host = Host::bind(address, HostConfig::default()).unwrap();
        let id = host.connect(address, 1, 0).unwrap();
        let peer = host.peer_mut(id).unwrap();
        peer.packet_throttle = 0;
        peer.packet_throttle_counter = 7;
        host.disconnect_now(id, 0);
        assert_eq!(host.datagrams.len(), 1);
    }

    fn receiver() -> Host {
        let mut host = Host::bind("127.0.0.1:0".parse().unwrap(), HostConfig::default()).unwrap();
        host.peers[0].state = State::Connected;
        host.peers[0].channels = vec![Channel::default(), Channel::default()];
        host
    }

    fn header(channel_id: u8, reliable_sequence_number: u16, command: u8) -> CommandHeader {
        CommandHeader {
            command,
            channel_id,
            reliable_sequence_number,
        }
    }

    fn movement(host: &mut Host, channel: u8, reliable: u16, sequence: u16, finger: u8) {
        let cmd = header(channel, reliable, protocol::COMMAND_SEND_UNRELIABLE);
        host.handle_send_unreliable(0, &cmd, sequence, vec![finger]);
    }

    fn report(host: &mut Host, sequence: u16, value: u8) {
        let command = protocol::COMMAND_SEND_RELIABLE | COMMAND_FLAG_ACKNOWLEDGE;
        host.handle_send_reliable(0, &header(0, sequence, command), vec![value]);
    }

    fn received(host: &mut Host) -> Vec<u8> {
        let events = host.events.drain(..).map(|event| match event {
            Event::Receive { packet, .. } => packet.data()[0],
            other => panic!("{other:?}"),
        });
        events.collect()
    }

    #[tokio::test]
    async fn two_contacts_then_single_contact_and_button_reports() {
        let mut host = receiver();
        // Moonlight sends one move for each changed finger, then a reliable controller snapshot.
        // C ENet counts the moves from 1 again.
        movement(&mut host, 0, 0, 1, 0);
        movement(&mut host, 0, 0, 2, 1);
        report(&mut host, 1, 10);
        assert_eq!(received(&mut host), [0, 1, 10]);
        for sequence in 1..=128 {
            movement(&mut host, 0, sequence, 1, 0);
            report(&mut host, sequence + 1, 11);
            assert_eq!(received(&mut host), [0, 11]);
        }
    }

    #[tokio::test]
    async fn late_movements_do_not_reopen_what_a_report_ended() {
        let mut host = receiver();
        movement(&mut host, 1, 0, 2, 9);
        movement(&mut host, 0, 0, 2, 1);
        report(&mut host, 2, 12);
        movement(&mut host, 0, 0, 1, 0);
        // Before the report that they follow.
        movement(&mut host, 0, 2, 1, 6);
        assert_eq!(received(&mut host), [9, 1]);
        report(&mut host, 1, 11);
        report(&mut host, 1, 11);
        movement(&mut host, 0, 0, 3, 8);
        movement(&mut host, 0, 1, 3, 8);
        movement(&mut host, 1, 0, 1, 7);
        movement(&mut host, 0, 2, 1, 0);
        movement(&mut host, 0, 2, 1, 0);
        assert_eq!(received(&mut host), [11, 12, 0]);
    }

    #[tokio::test]
    async fn reliable_fragments_start_a_new_group_only_after_reassembly() {
        let mut host = receiver();
        movement(&mut host, 0, 0, 2, 1);
        let fragment = header(0, 0, protocol::COMMAND_SEND_UNRELIABLE_FRAGMENT);
        host.handle_send_unreliable_fragment(0, &fragment, 3, 2, 0, 2, 0, &[9]);
        let reliable = |sequence| {
            let command = protocol::COMMAND_SEND_FRAGMENT | COMMAND_FLAG_ACKNOWLEDGE;
            header(0, sequence, command)
        };
        host.handle_send_fragment(0, &reliable(1), 1, 2, 0, 2, 0, &[12]);
        movement(&mut host, 0, 0, 1, 0);
        assert_eq!(received(&mut host), [1]);
        host.handle_send_fragment(0, &reliable(2), 1, 2, 1, 2, 1, &[13]);
        host.handle_send_unreliable_fragment(0, &fragment, 3, 2, 1, 2, 1, &[8]);
        movement(&mut host, 0, 2, 1, 0);
        assert_eq!(received(&mut host), [12, 0]);
    }

    #[tokio::test]
    async fn movements_arrive_after_any_number_of_reports() {
        let mut host = receiver();
        for sequence in 1..=70_000u32 {
            report(&mut host, sequence as u16, 11);
            if [100, 40_000, 65_536, 70_000].contains(&sequence) {
                received(&mut host);
                movement(&mut host, 0, sequence as u16, 1, 0);
                assert_eq!(received(&mut host), [0], "after {sequence}");
            }
        }
    }
}
