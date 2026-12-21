use std::collections::VecDeque;

use crate::packet::Packet;

pub const PEER_RELIABLE_WINDOWS: usize = 16;
pub const PEER_RELIABLE_WINDOW_SIZE: u16 = 0x1000;

/// Fragment being reassembled.
#[derive(Debug)]
pub struct IncomingFragment {
    pub(crate) fragment_count: u32,
    pub(crate) fragments_remaining: u32,
    /// Bitmap tracking which fragments have been received.
    pub(crate) fragment_bitmap: Vec<u32>,
    /// Buffer for the reassembled data.
    pub(crate) data: Vec<u8>,
    pub(crate) total_length: u32,
    pub(crate) reliable_sequence_number: u16,
    /// ENet timestamp (ms) when this fragment group was created.
    pub(crate) created_at: u32,
}

/// A command that has been received and is waiting to be dispatched.
#[derive(Debug)]
pub struct IncomingCommand {
    pub(crate) reliable_sequence_number: u16,
    pub(crate) unreliable_sequence_number: u16,
    pub(crate) packet: Option<Packet>,
    pub(crate) fragment: Option<IncomingFragment>,
    /// Number of fragments this command was reassembled from (0 = not fragmented).
    pub(crate) fragment_count: u32,
}

/// Per-channel state for sequencing and reassembly.
#[derive(Debug, Default)]
pub struct Channel {
    pub(crate) outgoing_reliable_sequence_number: u16,
    pub(crate) outgoing_unreliable_sequence_number: u16,
    pub(crate) incoming_reliable_sequence_number: u16,
    pub(crate) incoming_unreliable_sequence_number: u16,
    pub(crate) used_reliable_windows: u16,
    pub(crate) reliable_windows: [u16; PEER_RELIABLE_WINDOWS],
    pub(crate) incoming_reliable_commands: VecDeque<IncomingCommand>,
    pub(crate) incoming_unreliable_commands: VecDeque<IncomingCommand>,
}

impl Channel {
    // Reserve sequence numbers in queue order, including for packets that
    // will share a datagram. Zero is a valid reliable number after wrap.
    pub(crate) fn next_reliable(&mut self) -> u16 {
        self.outgoing_unreliable_sequence_number = 0;
        self.outgoing_reliable_sequence_number =
            self.outgoing_reliable_sequence_number.wrapping_add(1);
        self.outgoing_reliable_sequence_number
    }

    // C ENet restarts unreliable numbering at one after each reliable
    // command. Only delivery advances the channel, never a buffered arrival.
    pub(crate) fn advance_reliable(&mut self, sequence: u16) {
        self.incoming_reliable_sequence_number = sequence;
        self.incoming_unreliable_sequence_number = 0;
        self.incoming_unreliable_commands.clear();
    }

    pub(crate) fn accepts_unreliable(&self, reliable: u16, sequence: u16) -> bool {
        // A delayed movement must not overwrite the baseline for a new
        // contact. Drop early movements until their reliable state arrives.
        reliable == self.incoming_reliable_sequence_number
            && sequence > self.incoming_unreliable_sequence_number
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}
