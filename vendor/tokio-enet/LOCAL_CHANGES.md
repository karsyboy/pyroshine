# ENet controller input

Pyroshine uses the published tokio-enet 0.1.1 crate with sequencing patches. Its archive checksum and source revision are in
[UPSTREAM](../tokio-enet-patches/UPSTREAM). The BSD license is preserved.

## Sequencing

Moonlight can send two unreliable contact moves followed by a reliable
gamepad snapshot on the same channel. The next move can have sequence 1
again. Retaining sequence 2 across reliable deliveries would discard every
subsequent single-finger update in this pattern.

Advance the per-channel baseline only when reliable commands are delivered,
including buffered commands and completed reliable fragments. Discard
incomplete unreliable fragments from the previous group. Only accept newer
unreliable samples belonging to the current reliable sequence. This drops
early samples during reordering until the corresponding reliable state
arrives. A reliable fragment group remains queued until all fragments arrive,
even if the preceding gap closes first.

The sender reserves channel sequence numbers in queue order. Movements queued
after a reliable packet share its group even when sent in the same datagram.
Each reliable fragment advances the group. Unreliable fragments share the
current group. A reliable packet starts a new group before the unreliable
counter wraps.

## Unsequenced packets

The published crate rejects every unsequenced packet after group 1023, because the
window of groups already seen never moves. A client's clock probes, loss reports and
arrival reports then stop for the rest of the connection. Move the window as C ENet
does: to the window of the newest group, unless that group is more than 32 windows
ahead and therefore old.

## Moving a peer

A client whose address changed proves the new one with datagrams of its own on the control
port (`moonshine-core/src/session/stream/control/roaming.rs`). `HostConfig::intercept` picks
them out before ENet reads them, `Host::send_to` answers them, and `Host::set_peer_address`
continues the connection at the proven address. Unacknowledged commands are sent there at once
with fresh timers, which had grown while the old address did not answer.

## Measuring the round trip

Only acknowledgements measure the round trip. The published crate pings a peer that was sent
nothing for 500 ms, but counts unacknowledged packets too, so a client that gets one more often
(the answers to Nightjar's clock probes, every 250 ms) is never pinged. Only packets that ask
for an acknowledgement put off the next ping. `Peer::take_measured_round_trip` gives the
measurements themselves; the mean starts at 500 ms and needs dozens of them to be right.

## Sending lost packets again

The published crate sends an unacknowledged command again after `timeout_minimum` (5 s), the time
that C ENet lets a peer stay silent. A lost "rumble off" or HDR message, and everything behind it
on its channel, then came 5 s late. `ResendTimer` follows C ENet's rule instead: the mean round
trip plus four variances, twice as long after each resend, up to 2 s or four round trips, as
Nightjar's ENet does. The first measurement sets the mean; before it, the mean is 500 ms. The
peer's own `round_trip_time` keeps the crate's arithmetic, because the packet throttle uses it to
drop unreliable packets.

As in C ENet, a command that waits longer after several resends does not hold back a newer one,
and commands lost together keep their order. A peer is still given up only after 30 s of silence.
`Host::next_resend` tells when the next resend is due, so that the caller's wait can end then.

## A given socket

`Host::with_socket` runs a host on a `DatagramSocket` that the caller implements, instead of one that the host binds.
Pyroshine's answers each client from the address that this client wrote to, which a plain socket bound to all
addresses does not (`moonshine-core/src/session/stream/port_socket.rs`). Without it nothing differs.

## Validation

Run `scripts/vendor-tokio-enet.sh --check` and
`scripts/vendor-tokio-enet.sh --test` from the repository root with the
published archive in the Cargo cache. The mixed delivery tests exercise
repeated contacts, duplicates, channel isolation and reordered reports. A test loses datagrams
between two hosts and measures when their packets arrive.
For client validation see [controller acceptance](../../docs/NATIVE_CONTROLLERS.md#per-game-profiles-and-touchpad-mouse-acceptance).
