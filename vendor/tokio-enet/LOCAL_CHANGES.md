# Changes to tokio-enet

Pyroshine uses the published tokio-enet 0.3.1 crate with two patches. Its archive checksum and source revision are in
[UPSTREAM](../tokio-enet-patches/UPSTREAM). The BSD license is preserved.

## Measuring the round trip (0001)

`Peer::round_trip_time` is C ENet's mean in whole milliseconds. It moves by an eighth of the difference with each
acknowledgement, so it stays up to 7 ms off, which is more than the round trip of a home network.
`Peer::take_measured_round_trip` gives the newest measurement itself, which the web interface shows.

`rustfmt.toml` keeps `cargo fmt --all` at the crate's own style.

## Movements between reliable packets (0002)

Moonlight sends the movements of a finger unreliably between the reliable reports that begin and end a contact, on the
same channel. A movement that arrives after the report that ended its contact must not reopen it. The published crate
compares an unreliable packet only with other unreliable ones, so it delivers such a movement. It also takes every
movement for an old one once more than 32,767 reliable packets passed without any.

Only deliver an unreliable packet that belongs to the reliable packet delivered last, as C ENet does. C ENet keeps one
that comes before its reliable packet; here it is lost.

## What Pyroshine sets itself

- `Host::from_socket` runs on `ControlSocket` (`moonshine-core/src/session/stream/port_socket.rs`), which answers each
  client from the address that this client wrote to. A plain socket bound to all addresses does not.
- The crate gives a silent peer up after 5 seconds. `PEER_TIMEOUTS` in `control/connection.rs` makes that 30, so that a
  stream survives a moment without network and a client that changes its address.
- `HostConfig::intercept` picks a moving client's own datagrams out of the port, and `Peer::set_address` continues its
  connection at the address that it proved (`control/roaming.rs`).

## Updating

Nothing proposes updates of this crate: neither Dependabot nor the vendor upstream workflow follows it. Read its
changelog when Moonshine moves to a new version, and drop a patch when the crate behaves the same without it.

## Validation

Run `scripts/vendor-tokio-enet.sh --check` and
`scripts/vendor-tokio-enet.sh --test` from the repository root with the
published archive in the Cargo cache. The crate's own tests run two hosts over a simulated network that loses packets.
The patches add tests for the measurement and for late, early and repeated movements.
For client validation see [controller acceptance](../../docs/NATIVE_CONTROLLERS.md#per-game-profiles-and-touchpad-mouse-acceptance).
