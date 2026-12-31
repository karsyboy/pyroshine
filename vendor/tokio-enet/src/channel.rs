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

impl IncomingCommand {
    /// What orders unreliable commands: the numbers for [`is_newer`].
    pub(crate) fn unreliable_order(&self) -> (u16, u16) {
        (
            self.reliable_sequence_number,
            self.unreliable_sequence_number,
        )
    }
}

/// Whether an unreliable command was sent after another one. A sender counts its unreliable commands
/// from 1 again after each reliable command, so the number of that reliable command comes first.
pub(crate) fn is_newer(command: (u16, u16), other: (u16, u16)) -> bool {
    let ahead = |a: u16, b: u16| a != b && a.wrapping_sub(b) <= 0x7FFF;
    ahead(command.0, other.0) || (command.0 == other.0 && ahead(command.1, other.1))
}

/// Per-channel state for sequencing and reassembly.
#[derive(Debug, Default)]
pub struct Channel {
    pub(crate) outgoing_reliable_sequence_number: u16,
    pub(crate) outgoing_unreliable_sequence_number: u16,
    pub(crate) incoming_reliable_sequence_number: u16,
    /// The numbers of the newest unreliable command: that of the reliable command it was sent
    /// after, and its own.
    pub(crate) incoming_unreliable_order: (u16, u16),
    pub(crate) used_reliable_windows: u16,
    pub(crate) reliable_windows: [u16; PEER_RELIABLE_WINDOWS],
    pub(crate) incoming_reliable_commands: VecDeque<IncomingCommand>,
    pub(crate) incoming_unreliable_commands: VecDeque<IncomingCommand>,
}

impl Channel {
    /// Whether an unreliable command is newer than the newest one so far.
    pub(crate) fn is_newer_unreliable(&self, reliable_seq: u16, unreliable_seq: u16) -> bool {
        is_newer(
            (reliable_seq, unreliable_seq),
            self.incoming_unreliable_order,
        )
    }

    /// Whether an unreliable command is to be delivered: it belongs to the reliable command that was
    /// delivered last, and is newer than the newest one of those. C ENet does not deliver others
    /// either: a late one must not undo what the reliable command said. One that is early is lost.
    pub(crate) fn accepts_unreliable(&self, reliable_seq: u16, unreliable_seq: u16) -> bool {
        reliable_seq == self.incoming_reliable_sequence_number
            // The order says nothing about a distance of half the numbers or more.
            && (reliable_seq != self.incoming_unreliable_order.0
                || self.is_newer_unreliable(reliable_seq, unreliable_seq))
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreliable_commands_count_again_after_a_reliable_one() {
        let mut channel = Channel::default();
        for (order, newer) in [
            ((0, 1), true),
            ((0, 2), true),
            ((0, 2), false),
            // After the next reliable command.
            ((1, 1), true),
            ((0, 3), false),
            ((1, 2), true),
            // A sender that counts on, as this crate does.
            ((3, 9), true),
            ((u16::MAX, 10), false),
        ] {
            assert_eq!(
                channel.is_newer_unreliable(order.0, order.1),
                newer,
                "{order:?}"
            );
            if newer {
                channel.incoming_unreliable_order = order;
            }
        }
        channel.incoming_unreliable_order = (u16::MAX, u16::MAX);
        assert!(channel.is_newer_unreliable(u16::MAX, 0));
        assert!(channel.is_newer_unreliable(0, 1));
    }
}
