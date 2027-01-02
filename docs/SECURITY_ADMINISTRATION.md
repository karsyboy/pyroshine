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

Video and control use AES-128-GCM, or ChaCha20-Poly1305 for a
[client that asks for it](CLIENT_INTEGRATION.md#session-cipher). Both are authenticated ciphers of
comparable strength, so somebody who changes the client's choice on the way gains nothing:
the client and the host then use different ciphers and no stream starts.

Moonlight's audio and microphone packets use AES-128-CBC, which does not notice changes, and a
recorded microphone packet can be played again. Nightjar asks for
[authenticated packets](CLIENT_INTEGRATION.md#authenticated-audio), with which changed packets and
copies are dropped. The offer comes over RTSP, which Nightjar encrypts, so nobody on the way can
take it out unnoticed.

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

Every paired client can also read the MAC and broadcast addresses of the PC's network
adapters, to wake it, and whether Tailscale reaches that client directly. See
[what these answers hold](CLIENT_INTEGRATION.md#waking-the-pc-and-the-way-to-it).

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
| Audit | Sign-ins, failures, lockouts, password changes and every change (pairing, revocation, configuration, session end, restart, support bundle) are logged under the `pyroshine::audit` target with the session's public identifier and peer address. They are written whatever `MOONSHINE_LOG` says about other targets; `MOONSHINE_LOG=…,pyroshine=off` turns them off. Read them with `journalctl -u "pyroshine@$USER" -g pyroshine::audit`. |

If `management.json` is damaged, sign-in is refused (the file is left as it
is) until `pyroshine web setup --reset` replaces it. Deleting the file has the
same effect as a reset: the next browser needs a setup code.

### What the server fetches from the internet

Pyroshine makes these requests itself, over HTTPS and checked against the system's trusted
certificates. They tell the other side this PC's internet address and the version of Pyroshine.

| What | When | From |
| --- | --- | --- |
| List of Pyroshine's releases | When you select **Check now**, and once a day if you turn on automatic checks (off by default) | `api.github.com` |
| [NVIDIA's TrueHDR runtime](MANAGEMENT.md#download-nvidia-truehdr), 444 MB | Only when a signed-in administrator accepts NVIDIA's terms and selects **Download**. Never by itself, also not after an update | `pypi.nvidia.com` |

The TrueHDR runtime is native code that the server loads with its own rights. Its address, size
and SHA-256 are fixed in Pyroshine's source; neither the configuration nor a request can change
them, and a file that differs is deleted. NVIDIA's server could therefore refuse the download,
but not replace it. The files are in `~/.local/share/moonshine/truehdr/`, readable only by the
streaming user. Like `config.toml`, they are not protected from other programs of that user,
streamed applications outside of a [profile](PROFILES.md) among them. See
[what is checked and when](NATIVE_PRESENTATION.md#the-downloaded-runtime).

Support bundles are downloads of the same redacted archive `pyroshine diag`
writes; they cannot include other files.

## Local management interface

The tray and the `pyroshine pair`/`web`/`diag` commands use the service's
management interface on the daemon's private D-Bus bus. The same interface
is exposed by an optional desktop bridge. It has only what these need, and
[listing and revoking clients](#revoke-a-client). The private socket is restricted to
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

- **Moonlight** encrypts its handshake over HTTP with a key made from the PIN. A recording of
  that handshake gives the PIN away at once. Somebody who can change the traffic while you pair
  can use it to pose as this PC towards the client.
- **Nightjar** runs a SPAKE2 exchange over HTTPS (`PairingPakeVersion` 1), also from a pairing
  link. A recording does not help to guess the PIN. Each run lets the other side test a single
  PIN, and the result depends on the TLS certificates that both sides see: somebody in between,
  with a certificate of their own, fails even with the right PIN.

The operator enters the PIN in the same way for both. The certificate that is trusted is the
one whose key the client proved to have in the TLS connections of the exchange.

| Limit of the SPAKE2 exchange | Behavior |
| --- | --- |
| Wrong PINs | Five answers within five minutes that no right proof followed stop it for every client, until the oldest is five minutes old. An answer needs a PIN that somebody entered, or a pairing link, so nobody on the network can use this up alone. Meanwhile nobody is asked for a PIN and no pairing link is used up. |
| Time | The client has a minute for its proof. Nightjar goes away silently if the PIN was wrong, so the request fails only then. |
| Proof | Works once, and only over a connection with the certificate that started. Compared in constant time. |
| Requests over HTTP | Cannot reach, replace or end an exchange. |
| Pending requests | At most eight from one address (an IPv6 /64 counts as one), within the 32 above. |

PINs and keys are not logged.

What it does not protect against:

- **Hiding the offer.** Somebody who can change the traffic can remove the field from the
  unencrypted `/serverinfo`, or answer the new requests with 404. Nightjar then pairs as
  Moonlight does, and neither side says so. A pairing link still helps there, because it names
  this PC's certificate and Nightjar refuses any other.
- **A PIN for the wrong request.** Moonlight's pairing stays available next to it. Enter a PIN
  only for the device in front of you, and compare its address.

So pair on a network that you trust.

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

If the new file cannot be written, synced or renamed, for example on a full disk,
the change fails and nothing else happens: the old state stays in force, in memory
and on disk. Paired clients stay paired, and the operator can still revoke one once
there is space. Repair disk space, ownership, permissions or filesystem errors and
make the change again.

If only the directory sync after the rename fails, it is unknown which state is on
the disk after a power cut. Authorization is then disabled until restart, and no
client can be revoked before that. Repair the filesystem, and inspect the state file
before you restart: it may already have the change. A failed change that decides
about nobody's access, such as a client's name or the profile that it used last,
never disables authorization.

The server starts with a disk that is full if the state file needs no change.

Keep a protected backup of state and the matching TLS identity.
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
clients, run PC commands and use the clipboard until the operator changes it, in the web interface under **Clients → Permissions**. A change is saved at once and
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

The [profiles of a client](MANAGEMENT.md#choose-the-devices-of-a-profile) limit it as well: without the
**Main profile** it cannot see, start or continue the PC's own Steam, its other applications or Desktop Mode. A client
that was given no profile has the Main profile, and so has one that was revoked and pairs again.

A session in a profile with a [PIN](MANAGEMENT.md#protect-a-profile-with-a-pin) can be continued, taken over or
paused only by the devices of that profile and by the device that started it. The Main profile is not enough for that,
and neither is **Use other devices' sessions**. A device with both can still end the session, so that the PC stays usable
when somebody left a game running. Turn the permission off for a device that must not do that either.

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

## Revoke a client

In the web interface, select **Revoke** on the client in **Clients**; it revokes
that certificate.

To revoke from a terminal, run these commands as the streaming user, without
`sudo`:

1. List the paired clients and find the `fingerprint` of the one to remove:

   ```sh
   busctl --user call io.github.karsyboy.Pyroshine /io/github/karsyboy/Pyroshine \
     io.github.karsyboy.Pyroshine.Management1 GetClients
   ```

2. Revoke it. The command prints nothing when it worked:

   ```sh
   busctl --user call io.github.karsyboy.Pyroshine /io/github/karsyboy/Pyroshine \
     io.github.karsyboy.Pyroshine.Management1 RevokeClient s FINGERPRINT
   ```

If `--user` finds no bus or no Pyroshine, as on a host where nobody is signed in,
replace it with `--address=unix:path=/run/pyroshine-$USER/management-bus`, the
packaged service's own bus.

Both ways check who asks: the administrator's sign-in, or the streaming user on
the [management bus](#local-management-interface). The streaming ports offer the
operator nothing, because applications in a session and other local users reach
them too. `POST /unpair` on the HTTP port, which v0.26.0 and older accepted from
this host, answers 404.

Revocation removes that certificate and its known client IDs. An ID that another
certificate also uses stays, as all Moonlight clients use the same one. Legacy
IDs without a known certificate stay in the compatibility set, but cannot
authorize HTTPS. An unknown or already revoked fingerprint reports failure.

A paired client can also send **GET /unpair over HTTPS** for self-revocation.
The TLS certificate selects the credential: caller-supplied IDs/fingerprints
cannot revoke another client. Plain HTTP `/unpair` returns 404 for every caller.

Revocation clears pending approvals, drains in-flight launch/resume/cancel
operations, and stops the session before returning success if the revoked
certificate [owns it](#client-permissions). Another client's session goes on:
each resume replaces the keys and the authorization, so an earlier owner holds
nothing that still works. A client cannot hold its revocation up with a request
that it never finishes. Other paired certificates remain valid and may launch
again. If teardown fails, trust remains revoked but the operation reports failure. Existing TLS connections recheck trust on each protected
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
