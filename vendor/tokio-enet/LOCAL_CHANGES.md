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

## One host for a port

The published crate binds with `SO_REUSEADDR`, which for UDP lets any other program of the same user
that sets it too bind the port and receive the clients' datagrams, also a streamed application. Bind
without it. The option is of no use here: a closed UDP port can be bound again at once.

## Validation

Run `scripts/vendor-tokio-enet.sh --check` and
`scripts/vendor-tokio-enet.sh --test` from the repository root with the
published archive in the Cargo cache. The mixed delivery tests exercise
repeated contacts, duplicates, channel isolation and reordered reports.
For client validation see [controller acceptance](../../docs/NATIVE_CONTROLLERS.md#per-game-profiles-and-touchpad-mouse-acceptance).
