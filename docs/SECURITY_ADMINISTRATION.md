# Pairing, identity and revocation

Pair using the [web interface](MANAGEMENT.md#pair-a-client) or
[`pyroshine pair`](MANAGEMENT.md#pair-from-a-terminal). Both approve through
the server's management operations, using the exact pending request token and
the PIN shown by the client. The CLI waits for that request's completion;
accepted PIN submission alone is not proof of trust.

Approve only pairings you initiated. Check the requester address and, when you
can compare it, the certificate fingerprint. A remote client cannot approve
itself. Keep streaming on a trusted LAN/VPN.

On the streaming ports, only a paired client with [that
permission](#pairing-without-the-operators-pin) can approve: the former host-local
`/pin` page answers 410, because any local user or process could use it.

## Stream encryption

The [LAN/WAN policies](CONFIGURATION.md#stream) select the media encryption
requirements from the actual peer IP of each authenticated GameStream
`/launch` or `/resume`. By default LAN video encryption is not advertised
(mode `0`), and WAN media encryption is opportunistic (mode `1`). Mode `2`
requires encrypted RTSP and negotiated encryption of both audio and video.
Clients that advertise encrypted RTSP use it in every mode, even when video
is not encrypted. The browser streaming and management transports have their
own security mechanisms and are not governed by these settings.

Encrypted RTSP authenticates requests and replies using AES-128-GCM and
separate client and host nonce domains. Incoming authenticated counters must
increase strictly within a handshake. The HTTPS boundary reserves each
session key for one encrypted RTSP handshake; publication consumes that
reservation exactly once. Repeating a launch or resume with an already
admitted key is rejected, even if the key ID changed. The initial application
replacement confirmation prompt does not consume a key. After admission, a
failed or abandoned attempt still requires a fresh key for a retry.

The manager retains the fingerprints (not key bytes) of the 65,536 most
recent encrypted RTSP key admissions, independent of the host nonce ledger's
eviction. Once full, the oldest fingerprint is dropped for each new admission,
so no client can lock others out by filling the history. A client would have
to reuse a random key after tens of thousands of other handshakes for this to
matter, and a key that is still in use keeps its client counter, which still
rejects replayed requests. Legacy plaintext RTSP requests do not consume this
history, but remain subject to the configured policy. This history and the
nonce counters are in memory, not persisted across service restarts. Clients must generate fresh random session keys.

A running stream follows its client to another address only after the client answered a
random challenge there, sealed with AES-128-GCM under a key derived from its session key.
Requests that fail a check get no answer, copies of earlier requests are ignored, and
nothing is sent to an address that has not answered. An unencrypted stream never moves
to where the policy asks for encryption. As with QUIC, someone who already relays all of
a client's traffic can relay this too.

**Do not expose Pyroshine directly to the public internet.** Encryption is an
additional layer of protection, not an assurance that the network-facing
service is safe against untrusted peers. Initial discovery and pairing use
HTTP; the UDP discovery protocol and media headers are not entirely
cryptographically authenticated, and audio encryption uses CBC rather than
an authenticated encryption mode. The policy does not eliminate denial of
service or parser risks. NAT and VPNs may also change how a peer is classified:
LAN/WAN classification is a policy selector, not a trust or authorization
check. Use a trusted LAN or VPN and restrict the GameStream listeners by
firewall. Do not forward the separate management listener to the internet.

## GameStream client authentication

GameStream HTTPS requires a client certificate and proof of possession of its
private key on every TLS connection. Self-signed client certificates work
because pairing registers the exact certificate fingerprint. Pyroshine checks
that fingerprint against current trust before serving protected requests,
including HTTPS discovery and pairing confirmation. The HTTP `uniqueid`
parameter does not establish a client's identity.

Moonlight uses GameStream HTTP for discovery and the initial PIN or pairing-link exchange;
Nightjar pairs [over HTTPS](#how-the-pin-is-checked).
The signed pairing secret registers the client certificate before Moonlight
confirms pairing over HTTPS. A client with an unknown or revoked certificate
can complete TLS with its own key, but protected requests are refused. TLS
session resumption is disabled on this listener, so reconnecting requires a
fresh proof of possession. An open connection still checks current trust on
each protected request.

## Web management

The [web interface](MANAGEMENT.md) has its own listener (default
`127.0.0.1:47990`), separate from the GameStream ports, and its own
administrator authentication. Nothing else grants access: not a loopback
address (other local users and the streamed applications share it), not a
paired Moonlight certificate, and not the desktop tray, which only opens pages.

| Protection | Behavior |
| --- | --- |
| First password | Set with a one-time setup code (`pyroshine web setup`, valid 15 minutes, 5 wrong entries withdraw it). Only the streaming user can request one, over the same-user D-Bus interface. `--reset` replaces a forgotten password and signs out every browser. |
| Password storage | PBKDF2-HMAC-SHA256 with a random salt in `~/.local/share/moonshine/management.json` (mode 0600). The password is never logged. |
| Sessions | A new random 256-bit token at every sign-in, in an `HttpOnly`, `SameSite=Strict` cookie (`Secure` and `__Host-` over HTTPS). Only its SHA-256 is stored. Expiry after 7 idle days or 30 days; sign-out, password change and **Maintenance → Sign out** end sessions at once, including open event streams. |
| Guessing | 5 failed passwords or codes from an address lock it out for 30 s, doubling up to 15 minutes; a global budget slows distributed guessing. |
| Cross-site requests | Changes need a JSON body, a matching `Origin`/`Sec-Fetch-Site` and the session's CSRF token (`X-CSRF-Token`). No CORS is offered. |
| DNS rebinding | `Host` must be an IP address, `localhost`, this machine's name (on non-loopback listeners) or an `allowed_hosts` entry. |
| Remote access | Any non-loopback `address` requires `tls = true`; startup refuses otherwise. |
| Page content | Only the installed files are served (read once at startup; request paths are never file paths), with a strict Content-Security-Policy, `frame-ancestors 'none'` and `nosniff`. |
| Limits | 128 connections, 16 event streams, 1 MiB bodies (16 KiB except configuration saves), header and body deadlines. |
| Audit | Sign-ins, failures, lockouts, password changes and every change (pairing, revocation, configuration, session end, restart, support bundle) are logged under the `pyroshine::audit` target with the session's public identifier and peer address. |

If `management.json` is damaged, sign-in is refused (the file is left as it
is) until `pyroshine web setup --reset` replaces it. Deleting the file has the
same effect as a reset: the next browser needs a setup code.

Support bundles are downloads of the same redacted archive `pyroshine diag`
writes; they cannot include other files.

## Local management interface

The tray and the `pyroshine pair`/`web`/`diag` commands use the service's
management interface on the daemon's private D-Bus bus. The same operations
are exposed by an optional desktop bridge. The private socket is restricted to
the service user, and every method on either transport rejects other Unix users.
The application sandbox does not bind the private management socket into its
application runtime, but it is not a security boundary: do not treat same-user
processes as untrusted tenants. Approving a request still requires the PIN
shown by the client, and the interface never exposes session keys, pairing
secrets or private keys. It is not reachable over the network.

## Pending transactions

The server admits at most 32 pending pairings, of both kinds. Client IDs are limited to 256
bytes and certificates to 16 KiB. Approval has five minutes; the complete
transaction expires one minute later, including requests abandoned after PIN
submission. A single sweep task removes expired transactions within another
second. Expiry, replacement and cancellation wake the approval waiter. Disconnect
before approval removes its request, and completed or failed approved protocol steps remove
their transaction. Approved requests abandoned between protocol steps expire.
Older approval waiters cannot remove replacement requests. Challenges and PINs
are accepted once per transaction.

While the tray runs it notifies the operator about pairing requests;
repeated requests replace one notification. Without the tray, the server's own
desktop notifications are coalesced to at most one per 30 seconds, with at most
one notification worker, and do not wait for a click. They and the service log
name where to approve; no link approves anything by itself. Global shutdown
clears pending requests. New approval is required after restart.

## How the PIN is checked

Moonlight and Nightjar ask for the same PIN, but use it differently:

- **Moonlight** encrypts its handshake over HTTP with a key made from the PIN. Somebody who
  controls the network while you pair can try all 10,000 PINs against it.
- **Nightjar** runs a SPAKE2 exchange over HTTPS (`PairingPakeVersion` 1). Each run lets the
  other side test a single PIN, and the result depends on both TLS certificates: somebody in
  between, with certificates of its own, fails even with the right PIN. Pairing links use it
  too.

Limits of the SPAKE2 exchange: five answers within five minutes that no right proof followed
stop it for every client until the oldest is five minutes old. The host counts an answer
before the client can test the PIN. Nobody is asked for a PIN and no pairing link is used up
meanwhile. The client has a minute for its proof, which works once and only over a connection
with the certificate that started. Proofs are compared in constant time, and neither PINs nor
keys are logged.

Someone who can change the unencrypted `/serverinfo` can hide the field, and Nightjar then pairs
as Moonlight does. Pair on a network that you trust.

## Durable trust and migration

The existing data-directory `moonshine/state.toml` remains the source of trust.
`unique_id`, legacy `clients`, and `paired_certs` survive migration. New approved
pairings also store `client_certs`, a client-ID-to-fingerprint-set association.
An ID may have several certificates; one certificate may have several IDs.
The server does not guess associations between legacy sets. Legacy certificates
continue working; a newly approved pairing records its explicit association.
A legacy client ID alone does not prove ownership of any certificate.

Pair completion and revocation each replace the entire state file in one
serialized transaction. A private staging file is fully written and synced,
renamed over the old state, and the containing directory is synced before
publishing trust in memory or reporting success. An interrupted update leaves a
complete old or complete new file. The production service holds an exclusive
`state.lock` writer lock; do not run multiple servers against one state directory.

If persistence fails, authorization is disabled until restart. Repair disk space,
ownership, permissions or filesystem errors first. If a directory sync failed
after rename, the replacement may already be present; inspect the complete state
before retrying. Keep a protected backup of state and the matching TLS identity.
Stop the service before restoring a known-good backup. Do not delete state to
repair a parse error: that discards the server UUID and unrelated trust. A damaged
legacy file needs restoration from backup; migration cannot reconstruct missing
records. Restoring an old backup can restore revoked trust: reapply revocations
before exposing the server.

`state.toml` may also hold `client_metadata`: an operator name and pairing time
per certificate fingerprint. It is display-only and never consulted for trust;
versions without it ignore the table. Revocation removes a certificate's entry.

## Pairing without the operator's PIN

**Pairing links** (**Clients → Show code**) carry the host's certificate
fingerprint and a random 16-digit PIN and 128-bit passphrase. The client proves
that it has them without sending them. A link works once, for three minutes, and
stops after three wrong proofs; a new one replaces it. Only the signed-in operator
can make one. Treat it like a password until it is used.

**Another client's approval** needs the `approve_devices` permission, checked again
when the new client finishes. The new client gets no permission that its approver
lacks, and none that is off by default. A wrong PIN blocks approvals for
the same address (an IPv6 /64 counts as one) for 30 seconds, and the third within
five minutes for the rest of that time; the operator can still approve. The name a
new client shows is its own choice, so compare the address.

## Client permissions

Every paired client may do everything except turn the PC off, approve other
clients, run PC commands, use the clipboard and transfer files until the operator changes it, in the web interface under **Clients → Permissions**. A change is saved at once and
applies to a running stream: input the client still holds is released.

| Permission | Name in `state.toml` | Without it |
| --- | --- | --- |
| Start applications | `launch` | `/launch` answers 403. The client can still resume and end a session it owns. |
| Use other devices' sessions | `other_sessions` | `/cancel`, `/resume` and a `/launch` that would replace the application answer 403 while another client owns the session. |
| Keyboard | `keyboard` | Keys and typed text are dropped. |
| Mouse, touch and pen | `pointer` | That input is dropped. |
| Controllers | `controllers` | Controllers do not appear. After allowing them, reconnect the stream or the controller. |
| Microphone | `microphone` | Its audio is dropped. |
| Sleep, restart and shut down | `power` (off by default) | Its requests are refused. Allowing it also takes a [one-time setup](TIPS.md#turn-the-pc-off-from-a-device). |
| Approve new devices | `approve_devices` (off by default) | It neither sees nor answers pairing requests. |
| Run PC commands | `commands` (off by default) | It neither sees nor runs the [configured commands](TIPS.md#run-commands-on-the-pc-from-a-device). |
| Clipboard | `clipboard` (off by default) | It neither reads nor sets the [clipboard of a Game Mode session](TIPS.md#copy-and-paste-between-a-device-and-a-game). |
| USB devices | `usb` (off by default) | It cannot attach USB devices, and those it attached are unplugged. Even when allowed, this needs [`[usb]`](CONFIGURATION.md#usb). |
| Send files to this PC | `upload_files` (off by default) | It puts no file into the [transfer folder or a shared folder](#file-transfer). |
| Take files from this PC | `download_files` (off by default) | It sees neither the transfer folder nor the shared folders. |

A session belongs to the certificate that launched or last resumed it, whatever
address the client uses. A session started in the web interface belongs to no
paired client, so a client without `other_sessions` cannot touch it. The host
operator can always end a session.

`client_permissions` in `state.toml` holds only the differences from the
defaults, per certificate fingerprint. If trust cannot be read, a client gets no
permissions. Revocation removes the entry, so a client that pairs again starts
with the defaults. Versions without permissions ignore the table, allow
everything and drop it when they next save the file.

A [settings backup](MANAGEMENT.md#back-up-and-restore-the-settings) holds these permissions
but no certificate, key or administrator password. Restoring one needs a signed-in
administrator and never pairs a client: entries for clients that are not paired here are
ignored. It can set commands that Pyroshine runs, like any configuration change.

## File transfer

[File transfer](TIPS.md#send-files-between-this-pc-and-a-device) is off until the operator turns
it on, and then needs a permission for each direction that a new client does not have.

- **No path leaves its folder.** The kernel resolves each path from the open folder (`openat2`
  with `RESOLVE_BENEATH` and `RESOLVE_NO_SYMLINKS`), so `..`, absolute paths, links and
  directories that are swapped meanwhile lead nowhere. This needs Linux 5.6 or newer; without it
  every transfer is refused.
- **Names that start with a dot do not exist** for clients, for reading and writing. A shared
  home folder then does not give away `~/.ssh` or Pyroshine's own key. `/` and Pyroshine's own
  folders cannot be shared.
- **Only plain files are served**, never links, pipes or devices.
- **Nothing is replaced.** An upload arrives in a hidden file and gets its name once all of it
  came. A name that is taken gets a number. New files have mode 0600.
- **Limits.** A client sends one file at a time, four clients at once; eight downloads run at
  once. An upload states its size, which may be at most `max_file_mib`, and has to leave 512 MiB
  of the disk free. A transfer that stands still for a minute ends.
- **A change counts at once.** Transfers check the permission every second and end when it, or
  the client's trust, is gone.
- **`devices` of a shared folder are certificate fingerprints**, not names, because a new client
  chooses its own name.

The log says that a file was sent or taken and its size, but its name only at debug level.

## Revoke a client

In the web interface, select **Revoke** on the client in **Clients**; it revokes
that certificate. Without it, the host operator can use **POST** to the
loopback HTTP `/unpair` route, with peer, Host and browser-origin checks. It can
only remove trust, never grant it:

```sh
curl --fail -X POST 'http://localhost:47989/unpair?uniqueid=CLIENT_ID'
# For legacy state, or to remove one specific certificate:
curl --fail -X POST 'http://localhost:47989/unpair?fingerprint=SHA256_HEX'
```

URL-encode client IDs. Supply one target selector; a fingerprint takes precedence
if both are supplied. ID revocation removes all explicitly associated
certificates. Fingerprint revocation removes that certificate and its known ID
relationships. IDs still associated with other certificates remain paired.
Legacy unassociated IDs remain in the compatibility set when a fingerprint is
revoked, but cannot authorize HTTPS. ID-only revocation of an unassociated legacy
client fails with a request to use its fingerprint. Read `paired_certs` in the
protected state file to find legacy fingerprints; do not infer ownership from
set ordering. To revoke a known credential even when its legacy ID is ambiguous,
use its fingerprint. An unknown/already revoked target reports failure.

A paired client can also send **GET /unpair over HTTPS** for self-revocation.
The TLS certificate selects the credential: caller-supplied IDs/fingerprints
cannot revoke another client. Unauthenticated remote HTTP deletion is rejected,
and plain-HTTP GET `/unpair` returns 404. Older clients that issue an
unauthenticated GET during pairing cleanup must retry pairing normally.

Revocation clears pending approvals, drains in-flight launch/resume/cancel
operations, and stops the session before returning success if the revoked
certificate [owns it](#client-permissions). Another client's session goes on:
each resume replaces the keys and the authorization, so an earlier owner holds
nothing that still works. Other paired certificates remain valid
and may launch again. If teardown fails, trust remains revoked but the operation
reports failure. Existing TLS connections recheck trust on each protected
request. Revoked credentials cannot launch, resume or call other protected HTTPS
routes after restart without another operator-approved pairing.

## TLS identity permissions and recovery

New self-signed host identities use a TLS server leaf certificate. Existing
identities, including older CA-marked certificates, are loaded as stored so
paired clients keep their pinned host identity.

Generated keys, recovery journals and staging files use mode **0600**, including
under umask 000 or 022. Packaged systemd services also use `UMask=0077`. Existing
valid certificate/key files are loaded without replacement or chmod, including
custom administrator-managed paths. Broad existing key permissions produce an
operator warning; have the key's administrator set appropriate ownership and
mode 0600, accounting for any external certificate renewal workflow.

Initial creation uses an exclusive kernel lock at `PRIVATE_KEY.creation.lock`
and a private, synced `PRIVATE_KEY.creation.toml` recovery journal containing
the complete intended certificate/key pair. Publication never overwrites an
existing file. After interruption, startup completes only missing files from
the journal, requiring any existing file to match, then removes the journal.
Never publish or print this journal: it contains the private key. The lock file
is retained so concurrent creators always lock the same inode.

A partial externally provided identity without a journal, an incomplete pair
conflicting with its journal, or an invalid existing pair causes startup failure. Restore its matching file
from backup or complete the external deployment; the server will not silently
rotate a usable deployed identity. Provisioning does not follow dangling target
symlinks or recovery/lock symlinks. Usable administrator-managed certificate/key
symlinks remain supported. Interrupted temporary files are private and are not
authoritative; with the service stopped they can be removed after identifying
them. Keep identity directories owned by the service user and inaccessible to
untrusted writers.
