# Tyde mobile web/PWA

> Status: shipped as the versioned web/PWA client. The native iOS shell,
> root tooling, and obsolete production Tauri bridge have been removed.

## Context

Tyde previously contained a native iOS mobile client; external distribution is
unconfirmed. Native packaging coupled client releases to Apple review and
forced client and host to upgrade in lockstep. Tyde now serves the mobile client
as a **website / PWA** ("Add to Home Screen"). A thin, stable
loader page learns the paired host's release version and boots the matching
**versioned static bundle** (e.g. `tycode.dev/tyde/v0.8.19-beta.2/...`), so the
client protocol always matches the host. This decouples client releases from
App Store review.

## Mobile outbound write and recovery contract

Queue acceptance is not delivery. The browser bridge admits one encoded host
line through the existing bounded connection queue and returns
`Result<Accepted, SendRejected>`. `Accepted` identifies the connection instance
and an opaque client-local submission. It means only that the line entered that
connection's local queue. Callers never wait for a transport acknowledgement, and
the writer has no per-send reply oneshot.

The bounded data queue and connection control path are separate. Stop and typed
connection invalidation use a priority cancellation signal, so a full data
queue cannot prevent session teardown. Sequence or protocol invalidation
terminates the affected connected session and reconnects through the normal
backoff; it is not represented as a user Stop.

The transport exposes exactly four facts:

- `QueuedLocally`: admitted but not yet dequeued by the writer.
- `NotSent`: the session ended while the line was still queued, before dequeue.
- `TransportAcknowledged`: the transport completed the serialized write and flush
  for that line.
- `DeliveryUnknown`: the writer dequeued the line, then the session ended,
  failed, or timed out before `TransportAcknowledged`.

**A transport acknowledgement is never called delivered. `TransportAcknowledged` makes no claim that
the host received or applied the frame.** The boundary never correlates a
transport fact with a later server event and never infers server ownership or
application from it.

The mobile writer serializes exactly one logical line per write and flush. It
must not batch. That constraint is what makes one completed flush attributable
to one `TransportAcknowledged` submission through the byte transport.
`NotSent` is valid only before writer dequeue; every failure after dequeue is
conservatively `DeliveryUnknown`.

Writer work has a connection-liveness deadline. An I/O failure or deadline
cancels the entire connected session, classifies the dequeued and queued work,
emits the typed `Connecting` or `Retrying` status, and reconnects through the
existing `ReconnectBackoff`. Work from the dead connection is dropped and
is never replayed on the next connection. There is no second retry loop and no
automatic resend of user intent.

The UI recovery model follows those facts. On `Accepted`, submitted input moves
atomically from the composer into a client-owned pending record. Queued and
in-flight records remain silent; `TransportAcknowledged` retires them silently.
`NotSent` and `DeliveryUnknown` surface recovery, with ambiguous submissions
persisting until explicit dismissal. Resend is always deliberate. New-chat
recovery is host-scoped because no agent exists yet and ownership must not be
guessed.

Mobile is the only `AgentReplayMode::Lazy` client. `LoadAgent` followed by the
authoritative `AgentBootstrap` is the sole gate that marks mobile chat content
loaded; transport or protocol failures must therefore terminate that loading
state visibly rather than leave it pending.
Because nothing is attached before `LoadAgent`, the agent list's running/idle
state comes from `NewAgentPayload::turn_active` in `HostBootstrap`/`NewAgent`
and from `AgentTurnStateNotify` on the host stream for unattached agents (see
`21-bootstrap-streams.md`).

## PSK storage

The phone stores durable host identities in IndexedDB and keeps PSKs in a
separate store behind `PskStore`. The current implementation stores raw key
bytes encoded as base64; non-extractable WebCrypto storage remains future work.
Host summaries contain key IDs and fingerprints, never PSKs. Obsolete broker
fields in existing records are ignored without changing pairing identity.
Temporary relay/signaling grants are never persisted.

The versioned loader pins all executable artifacts with integrity hashes and
uses a strict same-origin script policy. XSS on this origin can act as the
paired phone, so third-party scripts must stay excluded. QR secrets stay in
fragments and are cleared before external navigation. See `web/README.md` for
loader integrity, release selection, CSP and deployment requirements.

## Transport and recovery

Managed traffic uses the relay-only WebRTC transport described in
`mobile-webrtc-turn.md`. Direct self-hosted pairing uses `/tyde/ws`. There is no
MQTT implementation or transport fallback. Mobile fetch deadlines, foreground
recovery and the manual Reconnect control cancel stalled attempts. Production
behavior is covered through real DOM, service HTTP and TURN/server boundaries
in `./dev.sh check`.

## Shared mobile layout

The Rust/Leptos UI imports Tyggs Web Shell through `wasm-bindgen`; it does not
copy the viewport algorithm. The pinned revision is
`c48397c1aee739bdcd94e8f814968e7645f9b704`, published on the shell
repository's upstream `main`. The unmodified archive was produced locally with
`npm pack --ignore-scripts` from that clean committed checkout.
`mobile-frontend/vendor/web-shell/PROVENANCE.md` records its checksum. The
unmodified JS is a local wasm-bindgen module, so Trunk includes it under each
versioned bundle and the existing executable-integrity manifest covers it.
The shared CSS loads before Tyde's appearance styles. The main-based archive
also includes upstream's native `keyboardHint()` API; Tyde web/PWA has no
binding/caller, so it remains inactive and measured browser geometry stays the
sole viewport path. Tyde enables the optional hidden-editing policy described
below.

`mobile-frontend/src/shell.rs` attaches one document owner after mounting.
In a browser or PWA it rebinds only when navigation replaces the header,
scroller or bottom region. The [native host](37-native-ios-host.md) also
renews that binding when the document becomes visible.
Component cleanup disconnects the navigation observer and destroys the owner.
Keyboard changes never remount the textarea. The shared textarea helper owns
composer sizing; programmatic draft updates synchronize the native field before
notifying it. Queued-message editing retains its separate existing behavior.
The same helper hides the keyboard when the focused composer is dragged down
(the usual phone chat gesture), shared with Tychat; Tyde adds no listeners.

The shared shell owns viewport geometry, safe areas, covered tabs, and measured
composer priority. Tyde supplies nested pane layout and glass appearance.
Measured start/end clearance is applied once, to the scroller's inner flow,
not to the scroller's own box. An empty pending-submission surface renders no
layout item. `followEnd: false` leaves transcript history anchoring with Tyde.
There is no legacy app-height controller or SafeArea wrapper alongside it.

The app-surface browser test exercises real mounted components through iframe
resizes (including 51px), draft/focus/selection retention, end clearance,
reading-history anchoring, all tabs, compact tab coverage/restoration, and
unmount cleanup. Existing composer, queued-editor, and transcript tests remain
part of `./dev.sh check`. The migration exposed and fixed programmatic draft
notification ordering, queued-editor CSS inheritance, and a compact footer gap
from an empty pending-submission element. These are DOM integration checks,
not evidence of native keyboard or existing-installation acceptance.

### Hidden editing and cramped new-chat setup

The recurring raised-composer investigation established a physical standalone
failure class: after a composer keyboard -> foreign Settings Search keyboard ->
return trip, WebKit reported a stale 492px visual viewport with no keyboard,
while the layout viewport was 793px. The shell was live and applying that raw
measurement. Blurring after the failure did not recover it. This is distinct
from the earlier investigation that established no fix and from the separately
landed double-tap zoom work.

The shared shell offers an optional `endEditingOnHidden` policy, default OFF.
Tyde enables it: the owner approved ending editing on background, so returning
users (including hardware-keyboard users) tap the composer to resume typing.
The shell ends root-owned editing while hidden, not after return, with no
replacement height or second viewport controller. Visible window blur, focus
changes and pageshow do not end editing; there is no foreground autofocus.
Draft and selection are retained. The existing foreground transport recovery
is untouched. The app-surface browser test covers the hidden/visible cycle.

The decisive matched-source reproduction ran in an actual iOS 27 Simulator
Home Screen web clip with real touches: composer -> Emoji -> Search Emoji ->
app switcher -> Messages -> switcher back with the composer still focused
(accessory-only, no keys, 725px viewport) -> landscape -> portrait. WebKit then
reported a 90.9px visual viewport with no keyboard on screen and the shell
collapsed to the top of the screen. The same flow with the policy enabled
returns unfocused at full height.

The user-reported Agents list showed visible tabs over a blank band: the shell
classified no keyboard yet sized itself to a contracted viewport. A physical
iPhone 14 Pro/iOS 27.0 reduced-DOM run also kept a stale 492px viewport after
blur, with the keyboard latch held and no keys. The shared shell now follows a
contraction only while an input owns focus, or as dismissal motion after that
owned focus leaves; the existing settle window ends dismissal, releasing the
latch and restoring layout height without a viewport event. A still-focused
stale contraction is indistinguishable from a keyboard and stays covered only
by the hidden-editing policy. Non-interactive cards no longer take focus: their
previous `tabindex=-1` let a plain group reclaim the stale viewport as an opaque
input owner. The app-surface browser test returns from background unfocused and
requires a 492px stale reading to keep the full shell with no keyboard state,
including after a focus attempt on a rendered dashboard stat card. Interactive
tabindex rows, confirmation backdrops, chat action menus and host-browser
directory rows remain opaque focus owners; while focused they can still follow
a stale contraction. Native acceptance of the original return path remains
pending; browser geometry assertions are not native keyboard proof.

One bounded physical iPhone 14 Pro/iOS 27.0 reduced-DOM comparison observed
hidden focusout, then native-first full-height/no-keyboard return (793px), same
field/draft/caret and successful keyboard reopening. Its overall CASE remains
FAIL: a later native Done harness selector was wrong, so candidate Done was not
verified. It was not a full compiled Tyde app, the unknown original phone or a
phone identified as Duo. Desktop rendered flows and Air Safari Simulator
baseline evidence are not physical iOS/PWA certification.

A separate actual-app Air Simulator finding showed introductory text behind
new-chat project/backend/session controls with the keyboard open. The measured
369px shell was correct: the floating setup+composer dock occupied 265px, while
the intro lived in an independent scroller. Setup now shares ordinary flow with
the introduction; only the composer stays floating. New-chat starts at the top,
while conversation history retains its existing bottom/history policy. Typed
selection, session settings and send paths are unchanged. Existing chooser flows
mount the full chat view, and the existing app-surface flow covers narrow, wide,
rotation-shaped and cramped layouts, reachable controls and non-overlapping
setup/intro. These checks do not manufacture native keyboard coverage.

Later scoped Air native-controller testing of the full `c3d449b8` baseline
observed a 253px setup/composer block in a 142px landscape usable viewport;
input/Send extended to y255, behind the keyboard. The large Safari case had
86px usable and the block started at y-167. The existing DOM flow now covers
these exact sizes and requires the whole input/Send to fit. Air's reduced-shell
Done/reopen/rotation checks succeeded, but its baseline returned with keys still
visible: this is not reproduction or prevention proof for the physical stale,
no-keyboard failure. Full compiled responsive candidate native QA is separate.

The first full compiled responsive candidate passed native input/Send hit tests,
Done and scrolling on Air's iPhone 17e standalone and 18 Pro Max Safari Simulator,
including landscape usable heights 142px and 82px. Its setup rows still spanned
x8..948 in a 956px viewport whose horizontal safe interval was x62..894. Tyde's
nested `.shell-flow` used fixed app gutters, bypassing the shared shell's
`.tws-flow` safe padding. The app flow now adds the existing shell left/right
safe tokens to its own gutters, without changing shell geometry or floating
chrome. The existing DOM flow supplies those measured CSS inputs across
rotation-shaped resizes and checks setup, introduction and composer bounds.
Scoped native follow-up on the full compiled candidate measured rows55..789
inside47..797 on17e, and70..886 inside62..894 on18ProMax. Setup text/controls,
scroll reachability, input/Send hit tests, native Done and portrait spot checks
passed. This was iOS27 Simulator standalone/Safari, not physical-device or Duo
certification; Send was hit-tested without a provider turn. The background-editing
policy was still OFF in that candidate.

Root-cause traces, before/after captures, provenance, native FAIL and cleanup
receipts are retained until user signoff in
`/home/tyggs/tyde-evidence/mobile-keyboard-viewport-recovery/HANDOFF.md`.
No existing-installation, full candidate rotation, VoiceOver or IME acceptance
is implied by source integration.

### Existing-installation acceptance still required

The document uses zoom-enabled viewport metadata with
`interactive-widget=resizes-content`, `viewport-fit=cover`, and the standard
`apple-mobile-web-app-status-bar-style=default`. The loader cache revision is
advanced; IndexedDB, pairing identities, bundle selection, and transport are
unchanged. Do not clear storage, unregister the worker, or reinstall to test it.

After the approved release is deployed, open the existing Home Screen icon and
verify the matching host/bundle version, retained pairings, and metadata update.
Exercise alphabet/emoji/search transitions without blurring, multiline drafts,
dismissal, history reading, rotation, background/resume, and lock/unlock. Check
visible pixels and touch reachability, including covered/restored tabs and the
absence of an extra message gap. Record hardware, OS, browser, and release.
Library device coverage does not certify Tyde's integration. Intermittent
startup/storage failures and Tychat's separate spacing deployment are not
claimed resolved by this migration.


### Completed-tap focus dependency update

The pinned shared-shell revision lets the browser focus an editable field after
its native tap completes. It removes capture-phase pointerdown focus, which
could start viewport movement during contact and lose focus on finger release.
Keyboard measurement, CSS, Rust bindings, draft ownership and explicit send
refocus are unchanged. Do not add a Tyde-only focus workaround.

The upstream regression reproduces the focus loss with trusted Chromium touch
and a real viewport contraction, and passes six reopen cycles after removal.
Its library checks pass 346 browser cases and three Rust/WASM cases. Four native
iOS 26.5 PWA contacts retain focus until intentional dismissal, but keyboard
bounds were not exposed to accessibility, so that farm run is not a full geometry
pass. Tyde's canonical workbench and clean-main gates remain required; a source
pin update is not a deployed Tyde release or exact-device acceptance.

### Bottom-inset regression: physical evidence

The beta.5 migration inherited the library's `max(10px, safe-bottom)` bottom
margin instead of Tyde's `max(8px, safe-bottom - 8px)`. Tyde now supplies its
original spacing through `--tws-bottom-gap`; the shared shell still owns all
viewport measurement, keyboard detection, compact layout and clearance. The
44px controls, default status bar and loader version-pinning policy are unchanged.
The inline app-surface DOM flow pins composer and tab proximity at both 0px and
34px safe-bottom inputs, instead of accepting any bottom above the viewport edge.
It failed against the old styles with `expected=26, actual=34`.

A bounded AWS Device Farm comparison on iPhone 12 / iOS 26.6 verified real
Home Screen launch. Tab measurements executed CDN-downloaded, SRI-verified
beta.4/beta.10 release WASM with an isolated offline synthetic host. Composer
measurements used exact-tag `ui-fixtures` builds with the same app CSS. Release
and fixture tab geometry agreed. Private HTTPS documents preserved loader CSS
and each version's metadata, but did not exercise production-origin pairing,
CSP, service workers or loader selection. No production account was used.

Both versions reported a 797px client/visual viewport on an 844px screen.
The fresh beta.4 legacy-translucent icon put that document at native y=0, with
47px safe-top and a 26px capsule inset: its physical bottom gap was 73px.
A fresh beta.10 standard-status icon put the document at native y=47, with
zero safe-top and a 34px inset: its physical gap was 34px. Native textarea
rectangles independently confirmed the coordinate origins.

Loading beta.10 in the same installed beta.4 icon, without reinstalling,
retained native y=0 and 47px safe-top despite the new document's `default`
status-bar metadata. Its capsule bottom moved up 8px (physical gap 81px), and
its top moved up 16px because the capsule also grew from 48px to 56px tall.
Restoring the inset repaired only the 8px spacing regression. The earlier
conclusion that the retained 47px strip could not be painted was incorrect:
client/visual height alone does not establish the paintable edge of a legacy
translucent icon. The standalone recovery below supersedes that conclusion.
Keep `status-bar-style=default`; fresh-install evidence supports it.

Served beta.9 and beta.10 app CSS, shell CSS and shell JS were byte-identical.
The manifest protocol version changed from 63 to 64 at beta.10. The loader
retains the saved bundle until incompatible-protocol repair; a pre-shell bundle
can therefore survive through beta.9 and switch at beta.10. The exact prior
bundle stored on the user's phone was not observed.

The first two allocations completed all 11 observations each. The third retained
seven observations, including the legacy-icon upgrade, but failed its subsequent
native icon-relaunch lookup; that relaunch is not a pass. iOS 26.6 did not expose
native keyboard accessibility bounds, so screenshots and actual keyboard-driven
viewport contraction are not a native-AX keyboard-suite pass. Exact-owner
hardware/OS, cold relaunch and existing-origin service-worker upgrades remain
separate acceptance gaps. Full measurements, hashes and original screenshots
are retained on the dev server under
`/home/tyggs/Tyde/mobile-bottom-evidence/`.

The fourth allocation passed all 14 observations, including an unchanged-to-fixed
CSS switch within the legacy icon. Closed and dismissed composer/tab gaps were
26px; the real keyboard-open gap stayed 10px. Shell height remained 797px closed
and 468px with the keyboard open; the client cap stayed 797px. Capsule/input
heights stayed 56px/44px. The physical legacy-icon gap returned from 81px to
73px, not to 26px: the retained 47px status-bar strip is explicitly unresolved.
All temporary cloud resources were deleted after four allocations.

The repository gate also exposed an unrelated descriptor-exhaustion test race:
`WatcherInitialize` exhausted the process descriptors while initial review-store
creation still needed a temporary file, so no `ProjectBootstrap` arrived. The
existing real-server flow now gates that injection on the received bootstrap;
it still creates real descriptor exhaustion at watcher initialization and keeps
every original error/recovery assertion. No production server behavior or test
timeout was changed.

A subsequent native run reached all 484 cases but timed out before the
retired-backend fork test's initial `HostBootstrap`. Unlike the shared fixture,
that case spawned a host with live CLI/model discovery enabled; host registration
awaits that unrelated discovery before bootstrap. It now uses the fixture's
existing discovery-disable flag while retaining the real provider factory and
all unsupported-fork/source-session assertions. This is server protocol coverage,
not provider-discovery conformance. Production code and timeouts are unchanged.

The drawer DOM flow also stalled with its reveal animation at time zero. A
visibility assertion reproduced the fixture error: the capsule was at
1369.53–1425.53px in a 437px viewport, below the shared test document's visible
area. The flow now anchors its fixture to the viewport bottom, keeps that new
visibility assertion, and retains every existing transition/geometry check and
timeout. No production animation or layout behavior was changed for this case.

### Retained translucent-icon status-bar recovery

Older Home Screen icons can retain the full-screen translucent webview origin
even after the document switches to default status-bar metadata. The measured
client/visual viewport can then omit exactly safe-top, leaving a dead bottom
band and content behind the clock. The shared shell, not a Tyde viewport owner,
initiates recovery only at unit scale, standalone, keyboard closed and no
editable focus, with positive safe-top and a screen shortfall within 3px of
that inset (at most 120px). Recovery is capped by both screen height and layout
height plus safe-top
minus the viewport offset. Fresh default-mode icons with zero safe-top keep
their shorter viewport and below-status-bar native origin. The shared scroller
is clipped below safe-top; header/flow clearance is still applied once. Recovery
also temporarily grows html and body: enlarging only the fixed shell still clips
its controls. That validated document paint surface is retained during typing;
only the shell contracts with the visual viewport. Original heights are restored
when the legacy layout signature disappears or on cleanup; overflow stays hidden.
No document recovery is initiated while an editable control is already focused.
Once recovery is validated, focus without viewport contraction preserves the
full shell height and 26px bottom gap. Actual contraction still follows the
visual viewport, including its transition before keyboard classification.

The app-surface DOM flow supplies the recorded 852/793/59px readings to mounted
components, asserts composer and all tab bottoms at 826px with a 34px bottom
inset even while focused without contraction, checks status-bar clipping and
reachability, and keeps the zero-safe-top composer at 767px. These supplied readings test the integration, not native iOS.
Only versioned shell assets change: root loader logic, service-worker precache,
selected-host switching, pairings and draft/send ownership are unchanged, so no
LOADER_CACHE bump is required.

On iPhone 14 Pro Max / iOS 26.5 (59px safe-top), the first height-only candidate
reported a 932px shell but visibly clipped its controls at 873px. Explicitly
growing html/body, with overflow still hidden, restored both pixels and
hit-testing at the bottom; changing overflow alone did not. This is why the
regression now checks document surfaces, not just capsule rectangles. The
private HTTPS Tyde fixtures retain beta.10 release/fixture WASM and swap only
the shell; current integration is covered by the mounted app flow. These runs
do not certify production-origin worker upgrades, pairing or the owner's exact
phone. Original images, runtime hashes and bounded-run reports are retained at
`/home/tyggs/Tyde/status-bar-band-evidence/`.

Keyboard follow-up reproduced a separate failure in the first recovery candidate:
restoring the shorter document during UIKit's pan put the header under the clock
and the composer 59px above its proper position. DOM Send center remained at 508px
while painted center was 449px; elementFromPoint at the painted center missed,
and two native taps submitted nothing. The unchanged beta.11 shell baseline had
matching 508px centers and one successful native Send, so that baseline did not
reproduce the owner's intermittent report. This demonstrates the offset failure
mechanism, not proof of the historical user's exact failure.

The shell now retains the validated document surface through focus/keyboard
transitions while keeping the same viewport offsets and contraction algorithm.
The mounted flow checks retained surfaces, legacy/fresh keyboard docking and
Send hit-testing without changing Tyde's send path, draft or backend ownership.
The physical harness derives tap coordinates from screenshot marker pixels,
not accessibility rectangles or DOM geometry alone; exact final device results
remain in the evidence directory alongside the rejected candidates.

The focus-retention follow-up failed in all three shell browser engines and
the mounted Tyde flow before correction. One bounded legacy-icon recheck on
iPhone 14 Pro Max / iOS 26.5 captured uncontracted focused frames at full height,
four software-keyboard openings and four successful native Send taps with
aligned painted/DOM centers. Closed spacing remained 26px and keyboard spacing
10px. The zero-safe-top path is unchanged and remains covered by the desktop
flow; this follow-up did not repeat the earlier fresh-icon device run.

## Exact selected-host release synchronization

The mobile dispatcher consumes the typed WelcomePayload.release_version on
the current host stream, even when protocol numbers are compatible.
RejectPayload.release_version enters the same selected-host coordinator.
There is no protocol bump: the existing optional, prerelease-capable field is
the authority; TYDE_VERSION and the mobile crate's package version are not
bundle identities. The loader exposes the target actually executing.

Selection is restored before frontend-attach replay. Only a single paired host
may be automatically selected; multiple hosts without a valid saved selection
show the picker. A background Welcome/rejection never changes that choice.
Live Welcome authority is invalidated on disconnect, replacement, reconnect,
or protocol failure. A terminal incompatible rejection retains the existing
sticky verdict after its rejected socket closes, without reviving its stream
or connection runtime; selecting that host can repair the incompatibility.

For a differing release, the loader fetches fresh manifest policy, checks exact
release/protocol metadata, and verifies all executable SRI before asking for a
reload. Preparation leaves the running UI mounted. Selection, stream authority,
operation generation and safety are checked again immediately before committing.
Superseded fetches are aborted. Browser failures have typed operation outcomes
and a persistent banner; they are not invented host business state. Missing
release metadata, unpublished builds, policy denial, protocol drift, SRI,
storage and bridge failures never select latest as a substitute.

Automatic commit is deliberately conservative: only workspace Home, with no
mounted chat/editor, open project/settings sheet, text draft, draft settings,
pending/recovery submission, voice activity/recovery, shell error or boot
pairing/auth handoff. Empty global text alone is insufficient: the composer
owns attachments and queue edits locally. No DOM scraping, forced blur or
unmount makes a switch safe. The banner asks the user to finish/save their work
and return Home; this change neither changes draft ownership nor touches the
composer, keyboard, shared shell or send path.

The selected identity and exact handoff must be persisted successfully before
reload. A confirmed matching Welcome also records the exact target, so later
revocation cannot silently replace it with latest. Cold starts still fetch the
network-only manifest and fail closed offline. A running disconnected client
does not reload from an old Welcome; existing disconnect/recovery behavior
remains unchanged. First launch without host truth bootstraps from the manifest.
Repeated switches to the same host/target/protocol are session-bounded; a
confirmed match resets the guard, and deliberate A > B > A selection is not
subject to a lifetime reload quota.

### One-time bootstrap for existing installations

The independently updated, unversioned root loader can acquire this behavior
without clearing pairings or requiring a protocol incompatibility. Its
tyde.loader.follow-host.v1 migration ignores an old remembered pin once and
boots the latest **capable** allowed manifest entry. The release generator
stamps followsSelectedHost: 1 only when that release's built HTML declares
tyde-follow-selected-host capability. Running new tooling against historical
artifacts does not mark them capable. No support floor is raised, and no
published historical executable is changed.

Publication ordering matters: the capable immutable artifacts and their
manifest entry must exist before migration activates. Updating only the root
loader leaves existing pins alone. After a successful capable boot the marker
is durable. An exact legacy QR/rejection repair before capability publication
retains its target but does not complete migration: on a later cold navigation
it remains eligible for the first capable bootstrap. A selected-host-owned
target takes precedence; intentionally switching to an allowed older host
after migration does not trigger
the migration again on the next cold navigation. Exact-target failures retain
the target rather than booting latest. Completion is written only after a
successful boot whose fresh manifest entry declares the capability, never by
preparation, commit, confirmation, or an incapable exact repair.

The coordinator records a selected host's typed release before waiting for a
safe reload. Thus a cold navigation during an A-to-B deferral targets B, not A;
recording authority itself never discards the running draft or mounts a bundle.
Selection changes retire the previous owner's target and remembered pin. Cold
startup also checks ownership against the persisted selection and readable
IndexedDB host identities, so forgetting A with B/C remaining can bootstrap
the picker even if A is now revoked. Unknown storage cannot prove a host was
forgotten. A still-selected known target remains fail-closed under the fresh
manifest, including while switching is deferred. Exact boot preserves the
owner rather than rewriting an anonymous target.

Direct origins explicitly declare `servedClientRelease` in their single-release
manifest. Cold startup runs that served executable rather than attempting to
load a replaced historical pin. It does not compare the new entry's protocol
against an old handshake, or overwrite selected-host authority before a fresh
Welcome/Reject. The declaration describes the bundle, not the running host;
developer bundle overrides still surface mismatches through the existing
coordinator. Shared-site exact-host startup and live-app safety are unchanged.
The Chrome loader flow covers different-protocol upgrades, repeated launches
without a connection, confirmation, retained pairings, malformed declarations,
policy denial, missing protocol metadata, tampering and offline startup.

The worker's network-first shell path picks up new loader code on navigation.
Worker activation/foreground resume alone does **not** replace an already
executing immutable WASM app. An installation still running old code therefore
needs its next real navigation/cold launch (iOS may retain a resumed document
until the PWA is closed). No storage clearing, re-pairing, protocol bump or
reinstall is part of this migration.

There is an unavoidable historical-client limit: selecting an immutable release
from before this coordinator executes that historical client's behavior.
It cannot learn selected-host switching retroactively, and its old rejection
repair can still act without selection awareness. The root loader preserves
that explicit older choice instead of repeatedly forcing a newer client.
Likewise, release identity is what the host advertises; a locally modified
binary advertising an existing published release is indistinguishable from
that release under the current handshake. Missing or genuinely unpublished
release identities are surfaced, not guessed.

### Evidence and remaining device acceptance

The canonical check mounts the real mobile surface and drives dispatch,
selection, deferred/unavailable banners, draft retention, delayed browser
preparation and reload commitment. Its loader suite also drives real headless
Chrome through HTTP, IndexedDB, CacheStorage and service-worker lifecycle:
an existing stored pin, independent root update before capability publication,
pre-publication legacy repair, one-time migration, retained pairing/key stores,
exact older-target switching, deferred A-to-B authority and forgotten-owner
invalidation with two remaining pairings,
repeat navigation, revocation, offline policy, SRI/protocol failures, storage
failure and bounded retries. It invokes the real release-manifest generator on
immutable artifact fixtures and checks that historical fixtures remain unmarked.

The loader fixture executes small SRI-verified JS modules and a hashed WASM
artifact, not a released Tyde WASM application or real phone pairing. The
mounted Rust suite covers the app half separately. These are not an iPhone
standalone acceptance claim. The existing Device Farm package replaces the
loader/CSP and its supervisor detaches the runner; it cannot certify this
storage/worker path unchanged. No device allocation, paid backend call,
production publication, release or tag is needed for these local checks.

The canonical gate also exposed two pre-existing server-sim ordering races.
The watcher flow observed unchanged contents at version 1 after its baseline
read returned version 0: the baseline preceded watcher initialization. It now
reads after the already-required watcher-ready listing, retaining the original
contents/version equality assertions. The plan-approval flow observed
awaiting_user when its independent HTTP query beat the protocol approval write.
It now observes the already-required completion, approved response and final
idle events before making the original HTTP idle assertion. The adjacent gated
scenario still checks that await stays active during approval execution. These
are fixture-ordering corrections, not server/provider behavior changes or
weakened assertions; the new ordering diagnostic remains privacy-safe.

## Unwanted focus zoom (2026-10-17)

The composer was not undersized: its shared-shell rule already rendered 16px.
Tyde's session search and rename inputs rendered 15px; manual pairing and
review comment/instruction textareas explicitly requested 13px. Custom-answer
and plan-feedback fields inherited surrounding small text. New-chat pickers,
appearance selectors, schema-driven session settings, queued editing and swarm
composition already requested 16px. Both mobile entry points retain
`width=device-width, initial-scale=1, viewport-fit=cover,
interactive-widget=resizes-content`, without a user-zoom restriction.

The responsible source is **Tyde's editing typography**, not the shared viewport
algorithm. A scalable `--text-input` floor now covers inherited editing text and
replaces the undersized search, rename, pairing and review declarations. It
retains larger parent/root text. Body/transcript typography, viewport metadata,
focus/blur/resume handlers and touch handling are unchanged. The vendored shell
and its upstream pin are unchanged: it still freezes geometry at non-unit scale
so intentional browser zoom/pan is not fought by another viewport controller.

### Native browser evidence and its limits

Evidence is retained on the development host under
`/home/tyggs/Tyde/mobile-zoom-evidence/`, especially `evidence-summary.json`,
`interactive/`, `rendered-control-provenance.json` and the reduction/source
scripts. Device: Device Farm iPhone 12, iOS 26.6, Safari 26.6/604.1, ordinary
browser mode, not an installed PWA.

The native reproducer uses **reduced DOM captured from the real compiled Leptos
fixture**, the exact source stylesheet and the byte-identical shared shell with
Tyde's explicit region bindings. Input values and message bodies are not part of
the reduction. It is not a running-Wasm/mobile-protocol certification. Native
full-Wasm attempts failed during bootstrap/automation and yielded no zoom
samples; an early stripped-Wasm fixture also had a stale preload integrity hash.
Those failed attempts are retained, not counted as passes. Desktop dev-instance
launch separately hit Tauri's existing 180-second frontend readiness deadline.
Neither startup problem is claimed fixed here. The eight device allocations,
including failed setup attempts, consumed 50.82 metered device minutes. All owned
farm resources, tunnels and temporary credentials were removed after capture.

Native coordinate taps, keyboard screenshots and the viewport probe established:

| Rendered control | Before font / focus scale | After font / focus scale |
| --- | --- | --- |
| Composer (negative control) | 16px / 1 | 16px / 1 |
| Rename | 15px / 1.066667 | 16px / 1 |
| Session search | 15px / 1.066667 | 16px / 1 |
| Manual pairing | 13px / 1.230769 | 16px / 1 |

All pages started at scale 1. Before the fix, computed text sizes stayed small
while the *browser scale* rose and the layout clipped. Afterward, the keyboard
remained open and the applied shell/visual viewport heights both measured 389px;
the composer also retained its normal 310px keyboard-pan offset. This is not a
scale reset or an artificial blur.

With the fixed stylesheet, landscape measured 844×326 and portrait 390×699,
both at scale 1 with matching shell geometry. A short Settings → Safari trip
with search focused retained scale 1 and 389px shell/viewport height. Intentional
native pinch-in reached 1.948789 and retained that exact scale after the same
app switch. The automated pinch-out command did not reduce scale, so it is not
claimed as a certified zoom-out test. No image-viewer pinch feature was added.

The former long-background/PWA keyboard-resume investigation remains
**unconfirmed and separate**. Its prior composer observations were already at
scale 1; this typography fix does not establish a shared cause or certify those
unmeasured trips.

### Regression and scoped diagnostics

The existing mounted `AppSurface` Wasm flow now checks real rendered composer,
rename, search, appearance selectors and pairing text, retains the same focused
control through `pageshow`, retains a search query, and checks larger root and
inherited editing text. Before the CSS fix, `./dev.sh check` failed this flow
specifically on the rendered 15px rename input; the remaining 324 mobile Wasm
cases passed. Native/backend behavior is unchanged; paid AI conformance is not
part of this UI-only change.

`mobile-frontend/e2e/viewport-probe.js` is a **dev/device injection script only**,
not imported into the shipped application. Its bounded, in-memory samples record
visual viewport scale/size/offset, layout and shell geometry, visibility/focus,
and computed font/line-height/text-adjust/transform/zoom. They never read input
values, identifiers, attributes containing user content, or conversation text.
The script has no network, storage, console logging or collection/export UI.
This separates browser zoom from text inflation, keyboard pan and stale layout
without adding a second viewport owner or shipped client telemetry.

## Double-tap zoom suppression (2026-10-18)

### Root cause in WebKit iOS

Rapid double-taps on the bottom tab bar (`.bottom-nav` gaps/edges and non-button
surfaces), headers (`.view-header`, `.chat-header`), composer dock margins
(`.chat-bottom-dock`), and scrollable content panes (`.chat-messages`,
`.view-body`) triggered native iOS smart-zoom / double-tap page zoom
(`visualViewport.scale` jumping to `1.02`–`1.60`).

Two separate WebKit mechanisms governed this behavior:

1. **`touch-action` is not an inherited CSS property.** Setting
   `touch-action: manipulation` only on `html, body` (`mobile-frontend/styles.css`,
   `mobile-frontend/index.html`, `web/loader/loader.css`) and `.btn, .nav-tab`
   left all non-button descendants (`<nav>`, `<header>`, `<footer>`, `<div>`,
   `<p>`, `.bottom-nav`, `.view-header`, `.chat-header`, `.chat-bottom-dock`,
   `.chat-messages`, `.view-body`) with computed `touch-action: auto`. In WebKit's
   UIProcess (`WKTouchActionGestureRecognizer` + `RemoteLayerTreeViews.mm`), hit
   testing consults the deepest layer's `eventRegion.touchActionsForPoint()`;
   descendants with `touch-action: auto` therefore re-enabled the native
   double-tap zoom gesture recognizer.
2. **`WKChildScrollView` (`overflow-y: auto`) bypasses `touchActionsForPoint`.**
   In `RemoteLayerTreeViews.mm`, `touchActionsForPoint(rootView, point)` walks
   layer views and returns `WebCore::TouchAction::Auto` immediately upon hitting
   a `WKChildScrollView` whose scrolled content is not in a separate child
   compositing layer with its own event region. Consequently, CSS
   `touch-action: manipulation` alone does **not** stop double-tap zoom inside
   `overflow-y: auto` child scroll containers (`.chat-messages`, `.view-body`).
   WebKit's second double-tap gate in `WebPage::potentialTapAtPosition`
   (`WebPageCocoa.mm`) sends
   `Messages::WebPageProxy::DisableDoubleTapGesturesDuringTapIfNecessary` when
   `m_potentialTapNode` (`localRootFrame->nodeRespondingToClickEvents(...)`) is
   non-null and `!m_potentialTapNode->allowsDoubleTapGesture()`
   (`Element.cpp`: `!renderStyle()->touchAction().isAuto()`). Because Leptos
   delegates `on:click` to `window` rather than registering a direct DOM `click`
   listener on elements, non-button targets inside `.chat-messages` and
   `.view-body` had `m_potentialTapNode == nullptr`, so WebKit skipped the
   `allowsDoubleTapGesture()` check and allowed double-tap zoom inside child
   scroll views.

### Fix and preserved capabilities

1. `mobile-frontend/styles.css`, `mobile-frontend/index.html`, and
   `web/loader/loader.css` apply `touch-action: manipulation` across
   `*, *::before, *::after` in addition to `html, body`, so every rendered
   surface in the loader, shell, and mounted app computes
   `touch-action: manipulation`.
2. `mobile-frontend/src/shell.rs` (`shell::install`) registers a direct no-op
   `onclick` listener on the `.mobile-app` root `HtmlElement` (and clears it on
   unmount). Every tap inside `.mobile-app` — including non-interactive nodes
   inside `overflow-y: auto` `WKChildScrollView` regions — now resolves at least
   `.mobile-app` in `nodeRespondingToClickEvents()`, sees
   `touch-action: manipulation` (`allowsDoubleTapGesture() == false`), and
   disables WebKit's double-tap zoom gesture for that tap.
3. Viewport metadata remains zoom-enabled (`maximum-scale` / `user-scalable`
   untouched), preserving intentional two-finger pinch-zoom, ordinary vertical
   scrolling (`overflow-y: auto`), text selection (`user-select`), and input
   focus without zoom (`>= 16px` editable typography).

### Physical iPhone 12 / iOS 26.6 Mobile Safari verification and scope limits

Content-free evidence is retained on the development host under
`/home/tyggs/Tyde/mobile-double-tap-zoom-evidence/` (`evidence-summary.json`,
`cloud-state.json`, and `interactive/`). Device: AWS Device Farm physical
iPhone 12 (`iPhone13,2`), iOS 26.6, Mobile Safari (`Safari/604.1`), ordinary
browser mode via temporary private HTTPS tunnel. All owned Device Farm projects,
runs, and local broker/tunnel processes were cleaned up on completion.

Honest fixture scope: the physical-device harness served **reduced DOM captured
from the real compiled Leptos fixture**, paired with the exact source
`mobile-frontend/styles.css`, `web/loader/loader.css`, and byte-identical shared
`vendor/web-shell/shell.js` + `shell.css`. It is a representative production-CSS
and shared-shell fixture, **not** a full running-Wasm or live host-protocol QA
session.

| Surface & native gesture (`iPhone 12`, iOS 26.6 Safari) | Before (`HEAD`) `visualViewport.scale` | After (fix) `visualViewport.scale` | Notes |
| --- | --- | --- | --- |
| `.bottom-nav` inter-pill gap double-tap (`x=195, y=712`) | `1.600000` (RED) | `1.000000` (GREEN) | Primary reported tab-bar zoom |
| `.bottom-nav` active tab button double-tap (`x=240, y=712`) | `1.000000` | `1.000000` (GREEN) | Button already had `manipulation` |
| `.bottom-nav` outer edge double-tap (`x=14, y=712`) | `1.000000` | `1.000000` (GREEN) | Stays unzoomed |
| Sessions `.view-header` double-tap (`x=200, y=72`) | `1.600000` (RED) | `1.000000` (GREEN) | Header double-tap zoom eliminated |
| Chat `.chat-header` double-tap (`x=200, y=72`) | `1.000000` | `1.000000` (GREEN) | Stays unzoomed |
| Chat `.chat-message` inside `.chat-messages` (`x=200, y=220`) | `1.021745` (`1.600000` with CSS-only) (RED) | `1.000000` (GREEN) | Requires both universal `touch-action: manipulation` and `.mobile-app` direct `onclick` |
| Chat `.chat-bottom-dock` margin double-tap (`x=12..15, y=712`) | `1.489687` (RED) | `1.000000` (GREEN) | Composer dock zoom eliminated |
| Sessions search `<input>` tap focus | `1.000000` (`16px`) | `1.000000` (`16px`, `height=389`) | Focus + keyboard contraction preserved |
| Chat composer `<textarea>` tap focus (`x=150, y=712`) | `1.000000` (`16px`) | `1.000000` (`16px`, `height=389`, `offsetTop=310`) | Focus + keyboard pan preserved |
| Chat `.chat-messages` vertical drag scroll | `scrollTop > 0` | `scrollTop = 418`, `scale = 1.000000` | Ordinary scrolling preserved |
| Two-finger native pinch-in (`scale: 2.0`) | `> 1.0` | `1.948789` (GREEN) | Intentional pinch-zoom preserved |

### Mounted Wasm regression coverage

In `mobile-frontend/src/app.rs` (`one_chat_mount_preserves_transcript_and_composer_draft`),
`assert_manipulation_gesture_policy` verifies on the real mounted `AppSurface`
in headless Chrome that `documentElement`, `body`, `.mobile-app`, and every
rendered descendant across workspace tabs (`bottom-nav`, tab buttons,
`sessions-view`) and chat view (`chat-header`, `chat-messages`,
`chat-transcript`, `chat-message`, `chat-bottom-dock`, `chat-input-container`,
`chat-input`, `chat-send`, `chat-send-menu-toggle`) compute
`touch-action: manipulation`, that `.mobile-app` has its direct `onclick`
listener installed while mounted and cleaned up on unmount, and that
`.chat-messages` retains `overflow-y: auto` and `.chat-transcript` retains text
selection (`user-select != none`).

### Collateral DOM gate repair

The recovered final gate failed the running-agent session-settings reachability
assertion. Instrumented Chrome output located that row at `(577, 109, 178, 44)`
in a `780 x 437` viewport, but its center hit another fixture's
`.chat-input-row.tws-composer` at `(0, 125.515625, 780, 56)`. That composer's
ancestor chain reached the shared document body without entering the current
`.mobile-app`; this was a stale test mount, not a clipped settings menu.

The chat-view helper and failed-load flow discarded their Leptos unmount
handles, leaving live chat controls in the shared document after their tests.
They now retain scoped mount guards, and the existing scroll flow also asserts
that dropping its mount removes the composer. All settings/Stop hit tests,
agent-stream routing, response preservation, and draft assertions remain.
Content-free hit/ancestor geometry diagnostics remain in the settings flow.
No gesture CSS, production behavior, or physical-device evidence changed.
Native text selection and image-specific zoom remain unverified by the physical
fixture; selectable computed styles and page pinch are not substitutes for them.

## Viewport reflow and transcript following (2026-11-04)

The current AppSurface reproduced a scroll defect in Linux WebKit 26.5:
starting at the end of the existing long-history fixture, actual browser
viewport changes from 951x585 to 382x580, then through 669x867, 385x571,
1194x834 and back to 382x580 left the thread 428, 387 and finally 677 CSS
pixels above its end. Chromium 149 kept the end in the same flow. No page
reload, visibility change, viewport API override or repaint was involved.

Tyde disables the shared shell's optional follow-end behavior because Tyde
owns history anchoring. Its content effect did not observe changes to the
scroller's own box. A scoped ResizeObserver now preserves that owner's
follow-end state across reflow, without taking over viewport sizing. History
readers, new-chat setup and hidden native panes keep their existing guards;
unmount disconnects the observer. The existing mounted AppSurface flow also
resizes a pinned thread with Chrome's automatic overflow anchoring disabled,
so a browser feature cannot conceal a missing application scroll owner.

The content-only scroll effect predates the shared-shell migration; commit
`01099962` introduced the explicit `followEnd: false` integration. This is
path history, not proof of the first affected release. The original customer
web loader version and nearly-blank Safari/PWA cause remain unestablished.
Linux viewport dimensions are not native Duo poses, software-keyboard or
Home Screen PWA evidence. The fixture's explicit missing-compatible-loader
warning remains visible; the fixture does not certify backend or pairing.

A separate Chromium compositor-scale diagnostic also retained the old shell
size during a width change at scale 2. This follows the vendored runtime's
documented pinch-zoom freeze contract, introduced in `01099962`; it was not
changed or assigned as the customer's cause. Native Safari/PWA transitions
and Root's visual acceptance remain separate requirements.

## Project boards (protocol 98)

Agents → Projects opens a single-column board. Each lane includes its nested
cards in the count. Cards use explicit board navigation targets to open a live
chat, resume a saved session, or disable chat navigation when unavailable.
The Move sheet sends lane or parent destinations and the card version captured
when opened. Un-nest sends the parent's lane. BoardState events alone change
placement; move errors remain visible until dismissed. Storage errors retire
the snapshot and remain explicit until a new server snapshot arrives. There is
no retry.
Lane editing and instructions remain desktop/tool-only.

Opening the page subscribes with BoardCommand::Read on the selected host;
reconnection subscribes again after HostBootstrap. Users who never open it send
no board commands. State and errors are host/project-scoped and cleared with
that host's runtime. Live labels use existing server-driven agent state. The page header includes
connection and bundle notices in measured layout, never over card actions.
Saved-session navigation leaves project binding to the server. Project deletion
retires the open board; HostBootstrap clears snapshots before resubscribing.
The move sheet keeps its note input mounted while destinations update.

No bundle version or protocol copy is maintained here. The canonical
`tools/build-mobile-web-bundle.sh` builds the current release's mobile assets
and generates an integrity manifest from `protocol/src/types.rs` (98), retaining
the normal matching-host loader path. `./dev.sh check` builds and exercises this
matching bundle; its browser stage also builds the debug-only fixture bundle.
The project-board WebKit phone flow runs in that existing stage and retains
`test-results/board-mobile-phone.png` and `board-mobile-move.png`.
