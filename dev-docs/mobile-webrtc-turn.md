# Managed mobile WebRTC transport

Managed mobile/web connections use one reliable, ordered WebRTC data channel
(`tyde.v1`, negotiated channel 0), with Cloudflare TURN as the required relay.
The local `/tyde/ws` endpoint continues to use WebSockets. Both feed the same
Tyde framed byte protocol into the existing connection handlers: handshake,
sequence validation, replay, chat, files, terminals, and voice stay server-owned.
There is no automatic MQTT or direct-network fallback.

The release guard compares RTC wire source independently of application/UI
versions. Local `ConnectStage` observations and literal timeout explanations
do not change that wire contract. Its narrow normalization still rejects
changed credentials, SDP authentication, framing, deadlines, or non-observational
callback bodies without a transport version increase.

## Connection establishment

1. Pairing keeps its durable host/device secrets and the QR-shared pairing key.
   New managed QR offers advertise WebRTC transport version 3. Existing stored
   managed identities can connect after both applications and the service update.
2. Each reconnect signs `POST /pairings/{id}/webrtc` with its role's pairing
   secret. Mobile also needs its current Tyde mobile session cookie. The service
   checks pairing status and issues fresh Cloudflare credentials and a scoped
   signaling grant. The host accept task retains its credentials across socket
   reconnects, renewing only within 60 seconds of expiry. They are never persisted.
3. Host opens the credentials' `signaling_url` as a WebSocket (HTTPS becomes
   WSS), with `Authorization: Bearer <signaling_token>` on the GET upgrade.
   While idle it sends the text frame `tyde-signaling-heartbeat` every 15
   seconds. The Durable Object runtime auto-answers `tyde-signaling-heartbeat-ack`
   without waking the object. Cloudflare's edge can keep answering protocol
   pings after its leg to the object dies, so an unanswered heartbeat at the
   next interval fails the socket. A new socket replaces the pairing's previous
   socket. A close, transport error or lost heartbeat reaches the existing
   jittered accept-task backoff.
   The host allocates no TURN peer until an offer arrives.
4. Mobile POSTs `MobileSignalCommand::Publish { description: offer }` with the
   same bearer authorization. The service holds that request until the host
   answers, returning `MobileSignalEvent::Description { description: answer }`,
   or `Failed { message }` when offline or the 60-second room expires. There is
   no 15-second HTTP exchange timeout on this held request; the existing
   60-second mobile negotiation bound still applies. Host receives the offer as
   a JSON text `Description` event, verifies its pairing-key HMAC, creates and
   signs the answer, then sends JSON text `Publish { description: answer }`.
   The socket returns `Waiting` only as the answer acknowledgement, or `Failed`.
   An acknowledgement while awaiting a description is a protocol error. There
   is no Poll command, polling loop, or transport fallback. SDP signatures still
   bind session ID, kind, and the complete SDP (including DTLS fingerprints).
5. The data channel adapter bounds chunks and receive queues. A write flush waits
   for the peer to enqueue every chunk, and backpressure propagates to the sender.
   Normal connection heartbeat and disconnect handling remain in the Tyde layer.
   Connections close before TURN credential expiration and reconnect with fresh
   credentials. Errors surface through the existing mobile connection state.

Cloudflare sees relay IP addresses, timing and volume. The service sees signed
connection descriptions. Neither can read the DTLS-encrypted application data
or forge peer authentication without the pairing key.

The pinned WebRTC dependency includes a small TURN driver queue-ordering fix;
see `vendor/webrtc/TYDE-PATCH.md` for its source and regression evidence.

## Reconnect recovery

The transport keeps a stream alive through the temporary ICE `Disconnected`
state, as defined by [WebRTC](https://www.w3.org/TR/webrtc/#dom-rtcicetransportstate).
Previously the native ICE agent detected five seconds of missing traffic and
the adapter immediately destroyed the connection. The real relay regression
drops traffic for eight seconds, restores it, and requires the same stream to
preserve bulk bytes and bidirectional acknowledgements. Browser/native coverage
also resumes its existing stream after the outage. `Failed`, `Closed`, channel
errors, and the existing application liveness deadlines still end the stream.
Host close diagnostics identify which connection task ended and its elapsed time.

A long foreground suspension is not evidence that a connected host is gone.
Mobile sends a heartbeat on the current authenticated stream and leaves the
workspace usable. Its probe deadline covers both sending and
the matching reply, allowing four measured round trips within the normal
one-second initial retry and twenty-second heartbeat bounds. An unanswered probe starts recovery; an expired outstanding
heartbeat or interrupted negotiation does not receive another probe window.
This budget is not a cold WebRTC setup guarantee.

The host resets failure backoff when an idle signaling registration has
already outlasted the maximum backoff interval. It then reopens immediately
on disconnect. Short registrations and failed negotiations still back off.
Previously an idle listener inherited up to 30 seconds of backoff even after
a successful registration. On November 20 the host logged a reset at
16:42:42 Pacific and the next matching Cloudflare upgrade at 16:43:12.
The incident's two later signaling POSTs reached the same pairing shard and
were canceled after 59–60 seconds without a host answer. No host remote-offer
event appeared until the successful 16:59:32 exchange. These observations do
not by themselves establish why those two offers were not answered. The host
now records registration, authenticated offer processing, answer publication
and channel-opening stages without credentials or SDP.

The shared browser timer layer owns and cancels individual `setTimeout` calls.
The former timer driver accumulated callbacks for cancelled long deadlines and
stopped scheduling the next event when its reference count exceeded 20. In the
real browser recovery flow, a 50 ms wait then slept until an unrelated 2-second
or 15-second deadline fired. Heartbeat, retry, signaling and frame-reassembly
timers all use the replacement; native timing remains on Tokio.

Non-signaling mobile service requests have a 15-second deadline covering both response headers
and the complete response body. Cancelling or timing out a request aborts its
browser fetch. The complete managed credential-and-negotiation attempt is bounded
by the existing 60-second connection deadline. Returning after a background pause
can interrupt an attempt that is still obtaining credentials or negotiating.

Losing a bootstrapped session reports `Connecting` and keeps cached state on
screen. A failed attempt, including a transport that ends before HostBootstrap,
reports `Retrying` with its cause until a session succeeds. Neither offers
Reconnect because the actor is already retrying. `Failed` means the actor has
stopped, and only then does the UI ask the user to act.
Request-stage and elapsed-time diagnostics contain no cookies or relay secrets.

The browser regression stalls real HTTP headers and bodies, restores the service,
and drives the recovery controls through a real TURN connection to a host. It
requires a fresh bootstrap and heartbeat reply. Before the fix, the initial
stalled response prevented even a second credential request.

## Network requirement

Native hosts connect to `turns:turn.cloudflare.com:443?transport=tcp` using
certificate-verified TLS over an outgoing TCP connection. Their WebRTC runtime
creates no UDP sockets or inbound TCP listeners, and rejects plain TCP and UDP
relay URLs. No router port forwarding is required. The service must return the
TLS endpoint explicitly; absence is an error rather than a transport fallback.

WebRTC's DTLS encryption still protects the application data end to end. TLS
additionally authenticates the Cloudflare relay and encrypts the host-to-relay
connection, including TURN control messages. TCP alone does not add encryption.
The service issues browser/mobile peers the same single TLS relay URL. The data
channel is reliable and ordered and the host leg is already TCP, so UDP relays
gave no benefit, while networks that silently drop UDP or port 3478 stalled
browser candidate gathering past its deadline. Relays may exchange UDP
internally; that does not require UDP access on either peer.

The MQTT crate, loopback override, broker settings and credential APIs have been
removed. Existing managed pairing records keep their identities and keys while
ignoring obsolete transport fields. Old public-broker pairings require re-pairing.

## Canonical contract

`protocol/src/types.rs::mobile_rtc` is the source of truth for relay credentials,
roles, signaling commands, session IDs and signed descriptions. Export it to the
companion service with:

```sh
python3 tools/export-mobile-rtc.py /path/to/TydeMobileService
```

The generated service module must be committed with the corresponding API change.
The application protocol version increases for the removal of broker fields and
settings. The WebRTC transport version and byte framing remain unchanged.

## Deployment

TURN is already deployed. Removing its predecessor requires a separate approved
service/schema rollout after clients use TURN. The companion service documents
migration `004_retire_mobile_broker.sql`, removal of IoT resources, and cleanup
of the obsolete signing key from the existing SSM SecureString. Pairing records
and encryption keys remain intact. The code-only deploy guard rejects these
infrastructure/schema changes. Local validation performs no production changes.

## Validation

`./dev.sh check` includes a real native TURN flow, server handshakes and replay
across reconnections, and a browser/native TURN test using the production byte
adapters. The browser fixture is bound to loopback and exists only for the suite.
Both flows transfer four MiB with a delayed reader and assert complete ordered
bytes. Native peers connect through a real TLS endpoint to the real TURN server;
the same flow rejects an untrusted certificate and a trusted certificate for the
wrong hostname before exercising successful transfer and reconnection. The
browser also sends immediately from its channel-open callback, checking native
startup event ordering before the bulk transfer. The native flow rejects a
different pairing key and a substituted DTLS fingerprint. Mobile DOM/service
flows exercise fresh credential minting,
authentication failures and invalid/expired grants.

The service suite exercises real HTTP boundaries for signaling isolation,
role/session binding, expiration, disabled pairings and credential issuance.
Cloudflare issuance in that suite uses a local HTTP fixture. Production DSQL,
Cloudflare and a physical phone still need a smoke test after an approved rollout.

## Owner revocation

Removing a managed device must revoke its Service pairing with the host's signed
`POST /pairings/{id}/revoke` before discarding the host credential. Local deletion
alone stops the listener but leaves discovery, relay credentials and signaling
active at the authority. A phone can then negotiate with an absent listener until
its connection deadline instead of receiving `pairing_revoked`.

The mobile actor keeps serving independent clients while the revocation HTTP
operation runs. A failed revocation emits the existing command error and retains
the credential needed to retry. A confirmed receipt must name the exact pairing
and the revoked state. The actor revokes runtime access and closes its tasks
before durable removal; a storage failure cannot preserve live access or let a
late connection restore it. Its retained revoked record permits a durable retry.
Direct pairings still use their host-owned token authority; they do not contact
the managed Service. Other devices and ordinary network retry handling are
unchanged. Native reconnect projects the Service's rejection through the existing
repair-required state and Re-pair action; no new timeout or UI status is needed.

### Historical scope

Source ancestry places the missing managed revocation call in `97868ca7`
(2026-07-07, managed Service integration), first included in tagged
`v0.8.19-beta.19`. The WebRTC negotiation and 60-second attempt deadline arrived
in `22cec0c8` (2026-09-12), first included in `v0.9.3-beta.10`. The host-matched
native shell path arrived in `5eb3af98`, first tagged `v0.9.6-beta.25`.
These are source/first-containing-tag findings, **not historical runtime proof**:
no old released binary or original phone session has been reproduced by this
investigation. The exact transport and build of the original report still need
correlation with Root's native evidence.

The managed branch of `native_shell_loads_exact_clients_with_retained_pairing`
uses `TYDE_THIN_NATIVE_SERVICE` to exercise a separately owned local Service,
real host commands, authenticated discovery and the source-built Wasm client
under the frozen native bridge contract. It asserts the actual rejection and
rendered repair action without a speed threshold; it does not establish Swift,
Keychain, real OAuth, production Service or physical-phone behavior. The ordinary
server flow also holds the revocation HTTP response to check independent-client
responsiveness, explicit failure, retry-credential retention and scoped removal.

The pre-fix run at Tyde source `563a7bbe` with local Service source
`c9d701823b2fb6bfefb1adc0e3fb4f8dee7c2fdd` failed the real client regression:
local owner removal completed, but the actual Service continued returning
HTTP 200 for the removed pairing's bootstrap discovery. The fixture used an isolated in-memory Service and development-HMAC
session, not Account or production credentials. Its RTC issuance was disabled,
so this proves the missing revocation across the auth boundary, **not a measured
60-second TURN negotiation or the original phone episode**.

The active WebSocket storage-failure regression also exposed a connection-scope
ownership leak: aborting the mobile bridge dropped plain `JoinHandle`s while
its reader, writer and application tasks kept running. The caller now signals
cancellation to a supervised connection scope rather than aborting its teardown.
That scope stops and joins its owned tasks, closes output, and runs canonical
host-stream unregistration, including project/review subscription removal and
terminal closure. Mobile deliberately rejects terminal controls with
`mobile_terminal_command`; the mobile regression retains that boundary and
checks EOF after revocation with a failed store write. The terminal protocol
flow cancels a desktop connection through the same supervisor, waits on a Linux
process-exit descriptor, and proves another connection's terminal remains usable.
These are actual completion events, with no sleeps or performance thresholds.


## Already-orphaned pairings and missing phone credentials

The forward revocation fix cannot revoke an old Service-active pairing after
its host secret has already been deleted. Nor can a missing answer establish
that authorization was revoked: an offline host or broken network can look the
same. No credentials are reconstructed, and no pairing or account is reset.

The connection owner now retains typed runtime negotiation progress through
its unchanged 60-second attempt deadline. If an authenticated offer receives
no host answer, the actual failure says that the host did not answer while the
actor keeps retrying. Missing credentials still use the distinct Re-pair state; silence
never establishes revocation. Relay allocation,
publication and channel-open failures name their own stage. This is an explicit
transport error with automatic retry, not a rejected-access claim or a shorter
timeout. A genuine failure replaces Connecting on the first occurrence; an
in-flight retry does not erase the last observed error.

Phone-local missing/invalid PSKs and device credentials are different. Their
store emits a typed credential error; the connection manager publishes its
failed status even when startup fails before creating the actor. Attach and
Connect callers do not replace that host-scoped failure with a generic Internal
shell error; pairing redemption still receives its failed-start result. The existing
Re-pair action is projected from that state without deleting the saved host.
A platform read denial remains a keystore failure, not proof of missing or
revoked credentials. The pre-Wasm native discovery boundary likewise preserves
missing credential, inaccessible credential storage and Service-emitted stale
host registration as distinct outcomes. An expired registration asks the user
to open the host and check Mobile access; transient discovery transport still
retries. Existing authoritative revoked-pairing rejection remains unchanged.

### Continuation evidence and regression scope

A retained source-built client from `c0c1a2a4` reproduced the remaining failures
in Chrome over real IndexedDB, loopback HTTP and loopback TURN: a missing phone
PSK produced only an Internal attach error; an HTTP 503 remained Connecting;
and an admitted, authenticated offer with no answer reached the original
60-second deadline and still remained Connecting. This transport fixture does
not claim to reproduce Service authorization or the original native episode.
Combined with the earlier real local Service HTTP-200-after-removal receipt,
it establishes the remaining admitted-orphan failure path without asserting
why a particular customer connection stopped answering.

The DOM regression drives local PSK and device-secret deletion, first-failure
visibility, automatic recovery through a real TURN/server connection, retained
pairing identities, and a real signed offer/HTTP poll with no answering host.
It advances the already-armed deadline only after that poll arrives, rather
than sleeping or imposing a host-speed assertion. The native loader regression
runs the real loader DOM, native bridge contract surface and HTTP discovery;
it distinguishes missing/denied local secrets, stale registration, transient
service failure and authoritative revocation. It does not execute Swift or
Keychain. No paid provider, Account, production Service or physical phone is
involved. QR-owned managed-probe/offer flows remain untouched.

Discovery screenshots are separate visual QA, not correctness assertions. The
retained Build 8 gate failed at an unasserted gateway `page.screenshot` with
`Page.captureScreenshot: Unable to capture screenshot`, before its text,
typed-outcome and storage assertions ran. The discovery flow no longer captures
diagnostic images; all six scenarios and their behavioral assertions remain.
The Chrome capture failure's internal cause is unknown, and this change does
not establish gateway correctness or repair Chrome.

When visual QA is explicitly requested, use the normal public browser or
dev-instance workflow in `backend-dev-instance-manual-qa.md` to capture the
actual changed UI separately. Retain original images and their source/browser
identity outside the correctness gate; a failed capture is incomplete visual
evidence, never a pass. No manual capture has been performed for this
harness-only change.

Source ancestry places the pre-actor PSK read in the original browser backend
(`01b5c569`, first containing tag `v0.8.19-beta.3`) and the three-failure
visibility threshold in `8f51ac33` (first
containing tag `v0.8.19-beta.25`). The native discovery collapse arrived with
`5eb3af98` (first tagged `v0.9.6-beta.25`). These are source ancestry findings;
only the retained current-source browser artifact was executed, not those
historical release binaries.


The first continuation gate exposed retained test-auth state: the preceding
native sign-in flow had completed an AuthFailed callback, and the new transport
flow reused it instead of a fresh document's unchecked callback state. The
fixture now scopes and restores that document-owned auth state, as the existing
service tests already do. Its behavioral assertions still require missing local
material, real failure projection and recovery; failure cleanup releases its
listeners and connections before reporting the assertion. The existing startup
and nonselected-host DOM assertions now require the connection owner's error on
the exact host, rather than the generic duplicate shell notice observed in the
before/after runtime captures. Selection and inactive-pairing isolation remain
required.


Root's review of the original `644f99eb` captures found the retryable error toast
overlaid the host heading and crowded Reconnect/dismiss. Retryable failure
presentation now reserves its own normal-flow space using the existing native
banner pattern, with cause and recovery controls in one grid row. The connection
owner emits the concise cause without an appended retry paragraph; automatic
retry and the unknown-versus-revoked distinction are unchanged. Original captures
remain preserved outside the workbench. The existing DOM dismissal flow also
requires heading clearance, readable cause text and aligned recovery controls
at phone widths; it does not depend on elapsed-time thresholds.

## Idle requests and compatibility (transport 2)

`spawn_device_accept_task` previously minted credentials on every failed
`connect_mobile_device_stream` attempt. Socket reconnect now reuses the task's
current 8-hour credentials; the transport's existing expiry deadline wakes an
idle listener for renewal. A successful connection starts a new accept task
and therefore obtains a new connection's credentials.

`/pairings/{id}/bootstrap` is a different API, not RTC credential minting.
`spawn_bootstrap_registration` previously performed a generation GET followed
by a registration POST, then gratuitously repeated the POST every 60 seconds.
The service's paired Resolve operation re-attests the stored descriptor with a
fresh 120-second response lease; registration does not expire. Register once
per descriptor/runtime instead. Descriptor changes still replace registration,
and failed registration remains an explicit error. The reported approximately
36-second GET cadence is not produced by that 60-second timer in this source;
new listeners and registration failures could repeat the initial GET. Local
content-free diagnostics now identify registration, credential minting, and
socket reconnect failures separately; production cadence was not measured.

The `tycode.dev/tyde` loader reads the published manifest and selects the exact
host client release. Native bootstrap compares the descriptor's application
protocol, transport protocol, artifact hash and native ABI to that manifest
before loading it (`web/loader/native-bootstrap.js`, `loader.js`). The desktop
also rejects a published descriptor with a different transport version. Both
RTC peers reject credential protocol versions other than 3 before connecting;
credential mint requests explicitly advertise version 3. Version 3 is the v2
push protocol plus the host heartbeat in step 3. A grant for another version
must not be returned to a v3 request: these clients reject it.

Deploy the matching service contract first (TydeMobileService 3def8a9 accepts
versions 1, 2 and 3), then publish a new immutable desktop/mobile release whose
manifest advertises transport 3. Do not overwrite an old version's
mobile bundle. Existing pairings keep their secrets; no re-pairing is required,
but each desktop needs its matching client bundle. Until that bundle is
published, a new desktop fails publication compatibility explicitly. The service
may preserve an isolated v1 legacy path during rollout. A v1 host must select
its published v1 mobile bundle through the bootstrap descriptor, not cause a
v2 client to downgrade transport or accept v1 credentials. Unsupported versions
and role/transport mismatches must fail explicitly. This source change does not
itself publish the mobile bundle or cut a release.
