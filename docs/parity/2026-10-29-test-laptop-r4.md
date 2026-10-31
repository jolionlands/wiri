# test-laptop R4 checkpoint, 2026-10-29 UTC

The combined fractional-spacing, hotkey-selection and signed-axis-scroll source
passes all 17 qualification gates. The full Rust run passed 2,037 tests: 2,016
library, one daemon and 20 CLI tests. One documentation test remains ignored.
The desktop-dependent screenshot test was excluded from that run and passed
separately in the interactive session. Release all-target checking and the build
used `RUSTFLAGS=-D warnings`, release mode and two build jobs.

The seven focused groups passed, including 20 fractional-spacing, 20 axis-scroll
and 13 pinned-hotkey regressions. These overlap the full suite and are not added
to its count. Both pure CI script fixtures passed. The full run initially exposed
two layout regressions: a stale config-object identity assertion and a one-pixel
height allocation change. The final source checks inherited config values and
preserves existing integer-height rounding; numeric height expectations stayed
240/264/248.

## Implemented behavior

- Canonical fractional gaps and signed logical struts survive global, output,
  named-workspace and runtime merging before one output projection. Physical
  reserve aliases retain their units. Proportional width calculations retain
  fractional work extents and carry the accepted logical client request into IPC.
- The hotkey list follows the pinned essentials/order, title precedence,
  action-specific fallbacks and literal Mod eligibility. Typed command metadata
  replaces description parsing from Debug text.
- Optional axis factors preserve explicit zero and resolve axis override, base,
  then identity. Application wheel scaling composes the mouse and window-rule
  factors after binding dispatch; residuals remain independent by axis. Mouse
  natural scrolling reverses both application axes. Button scrolling retains
  its window-rule-only scaling contract.

## Native scroll result

The unchanged H87 fixture passed **12/12**, versus **5 pass / 7 fail** on the R3
baseline. Property-only overrides, negative/zero factors, mixed base overrides,
interleaved residuals, window-rule composition and natural scrolling all changed
from failing to passing. Baseline/scalar controls, binding precedence, tagged
reinjection bypass and owned cleanup also passed. Every gate was checked;
runner errors and cleanup issues were empty.

This fixture sends untagged synthetic wheel input to its owned receiver and
observes native application messages. It establishes no physical mouse/touchpad
identity or independent touchpad routing through WH_MOUSE_LL.

## Reproducible evidence

All paths below are on test-laptop, under `C:\wiri-dev`:

| Evidence | Path relative to that directory |
| --- | --- |
| Source status and per-gate logs | `evidence\parity-integration-r4-20261029-030642-cce203dc-*` |
| Separate graphics proof and frozen file manifest | `evidence\parity-graphics-freeze-r4-20261029-031415-f3cdfb27-*` |
| Native H87 summary, verdict, details and artifacts | `evidence\resume-focused-axis-native-r4-20261029-031535-2f910714` |
| Immutable 242-file snapshot | `wiri.worktrees\verify-parity-r4-20261029-031415-f3cdfb27` |

The frozen manifest SHA256 is
`A27BD14D85710ED250868CFD67D7915BEE088EC6425BCF6EE6AC2F880B0F5918`.
It records all 186 compile inputs, support/read dependencies, the entire scripts
tree, the reviewed runner and both exact release binaries. Source and script
hashes were checked before and after execution. The local checkout matches all
186 compile inputs after CRLF normalization; 53 also match byte for byte.
The local formatted import changed only the 35 owned files. All but the two
reviewed layout repairs match the preceding formatted attempt exactly.

The mutable remote checkout's Git HEAD remains `f217e15`; the source overlay was
built from local parent `0f1c4fc`. Neither HEAD alone identifies the tested build:
the evidence manifests and frozen binaries do.

## Remaining work

The matrix now has **303/396 applicable rows done (76.5%)**, with 93 partial
and 89 N/A. The three promotions follow whole-contract review of gaps, struts
and hotkey-list curation against their source and native evidence. Native spacing
and hotkey-panel checks have now passed as recorded below. Tiled-height ownership
and resize are source-qualified at `1cb2a25`; the later
`381ce11` checkpoint qualifies the effective-list and rule/admission
lifecycle cases recorded below. Appearance projection, other height lifecycle
routes, general viewport anchoring and hardware coverage remain open. Selected
tiled-height behavior at `381ce11` now has the bounded 96-DPI native evidence
recorded below.

The wheel-binding follow-up is now fixed and qualified separately below.
The later floating-height routing implementation passed 25 source tests and the
2,066-test suite at `69e0eb7`; its selected owned native behavior then passed
14/14 at 96 DPI. That native evidence does not cover the later tiled-height source
correction; the separate [current-source native run](#owned-native-tiled-height-lifecycle)
does. Actual mixed-DPI hardware and the separate explicit-focus/admission
interaction exposed by native setup remain open.

The earlier full R3 desktop cycle remains failed: 735 pass, 111 fail and one
cursor-restoration phase error. This focused result does not replace it.
The initial R4 run did not remeasure performance. The later source `381ce11`
[owned target-acknowledgement run](#owned-target-acknowledgement-performance)
adds a bounded measurement; the R3 observations in [PERF.md](../PERF.md) stay
historical and use a different endpoint.

## Mouse-scoped wheel-binding follow-up

After checkpoint `a62d10d`, four pure pointer regressions reproduced a block-order
bug: the legacy merged natural-scroll flag let a later touchpad block change mouse
wheel bindings. Both mouse-before-touchpad cases failed; both reverse-order
controls passed. The pointer binding consumer now reads
`config.input.mouse_scroll.natural`, matching the application-wheel path. The
unchanged four tests pass for both vertical and horizontal wheel directions.

The follow-up passed all 11 required gates: source integrity, formatting, all-target
checking, four origin regressions, all 14 pointer tests, the full Rust suite and
the release build. The full suite passed **2,041 tests** (2,020 library, one daemon,
20 CLI), with zero failures, one ignored documentation test and the separate
graphics test filtered out. The two CI fixtures inherit the unchanged R4 proof.
All 187 compile inputs, four support files and two read dependencies match the
local checkout byte-for-byte or after CRLF normalization. Only the two tested
pointer files were imported. This follow-up has no new native, graphics or
performance result; the earlier native H87 proof remains bound to R4.

test-laptop evidence prefixes under `C:\wiri-dev\evidence`:

- Baseline: `pointer-origin-red-20261029-032523-b73f7b5b`.
- Qualified fix: `pointer-origin-green-20261029-033610-532d8328`.

The formatted two-file archive SHA256 is
`BEA99578E1E8F33C00D9A0F140479697CF29CF54FC206F1DB3B2D5CC21B14A3B`.
The first GREEN launcher stopped before testing because of a PowerShell 5 JSON
array wrapper in the baseline support/read manifests. The replacement verifier
accepts only that exact pinned shape, writes fresh flat records, and leaves the
original proof unchanged. The successful run completed all required gates.

## First native spacing and panel runs

Both native fixtures executed against private compositions of the immutable R4
snapshot, with the original source and binaries unchanged. Neither run is clean.

Spacing stopped before any geometry case: the sole configured named workspace
was also the initial workspace and contained startup windows. The exact ownership
assertion rejected that setup. All owned windows and its daemon exited without
forced termination. Evidence is
`resume-focused-task15-spacing-r4-20261029-034220-1aa38017`.

The panel completed both cases, registering the expected 11 bindings and showing
8 bound rows or 20 rows with placeholders. Both owned overlays preserved the
foreground window and fit the observed 1366x768 desktop at 96 DPI. Root verified
the PNG hashes and inspected both: row order, custom titles, null omission,
command heads, ellipsis and screen fit were correct. Markup was literal text;
Pango/font parity remains partial. The run is red because its cleanup checker
called `WaitForExit` on a detached process object. A separate process check found
no retained Wiri daemon. Evidence is
`resume-focused-task16-panel-r4-20261029-034659-e1ca7dd2`. Neither first-run result
promotes a parity row or replaces the failed full R3 desktop cycle.

## Qualified native spacing and panel follow-ups

The isolated spacing revision declares a startup workspace before its private
fixture workspace. Ownership and geometry assertions are unchanged. The rerun
passed **7/7 gates**, both cases, all 11 artifact hashes and both owned cleanups.
There were no runner, cleanup or post-run graph errors. At actual 96 DPI:

- Gap 2.5 became 3 physical pixels. The two visible frames began at x=3/411,
  each 405 pixels wide; IPC agreed. Rounding only in physical space would have
  produced the incorrect 406-pixel width.
- Left strut -4.5, right strut 0.5 and proportion 0.8 yielded x=-4 and width
  1,095, with native/IPC agreement; physical-only rounding would yield 1,096.

Root verified all 11 retained artifact hashes and viewed both screenshots.
The tested output work area was 1366x728 at scale 1. Synthetic 1.5x tests remain
separate from real mixed-DPI hardware qualification. Height, camera precision
and appearance are outside this fixture's contract.

The panel revision holds process/RPC references in shared mutable owner state,
so the cleanup function clears its caller's disposed references. The original
cleanup checks and all feature oracles remain unchanged. A pure extracted-function
regression failed with the original and passed with the revision, including
repeated cleanup and disposal-error rejection. The native rerun passed **7/7
gates**, both cases, with empty runner/cleanup errors and unchanged source graph.
Both PNGs are byte-identical to the SHA-verified images root already inspected.
The curation observations above therefore apply to this clean run. Literal markup
and output/font coverage remain partial.

Final evidence prefixes under `C:\wiri-dev\evidence`:

- `resume-focused-task15-spacing-r4-r2-20261029-035056-b8b0d19e`.
- `resume-focused-task16-panel-r4-r1-20261029-035202-3f19c389`.

Both runs use the exact immutable R4 production source and binaries, plus two
recorded fixture/runner overlays in separate private compositions. Their final
metadata report exit zero, a finish timestamp, no error and no post-run graph
error. They establish focused native behavior; the earlier full desktop run
remains failed and performance has not been remeasured.

## Floating height presets: source qualification

The initial floating-height baseline failed 14 semantic assertions and passed
both tiled controls. The shared engine now consumes fixed/proportional height
presets for floats, remembers configured order per window, handles explicit-height
reset and preset-list reload lifecycle, and resolves the explicit target's
output/workspace configuration and scale. Its first 16 height tests, all 20
backend-message tests and the full **2,057-test** suite passed all 11 required
source gates and the release build.

Three additional regressions then passed two controls and failed one meaningful
assertion; the full height group was 18 pass / 1 fail. At synthetic scale 1.5,
proportion 0.4 of a 1,000-physical-pixel work area produced 400 physical pixels
instead of 401. The correction rounds and clamps the logical height before
scaling the native request, following pinned niri's floating-height setter.

The nineteen-test source qualification passed **19/19 height tests**, all **20 backend
tests** and **2,060 full-suite tests** (2,039 library, one daemon, 20 CLI), with
zero failures, one known ignored documentation test and the separate graphics
test filtered out. All 13 required gates and the release build returned zero.
The run finished at 04:34:44 UTC with no error and `source_qualified=true`.
All **194 pinned inputs** (188 compile inputs, four support files, two read
dependencies) passed integrity checks.

test-laptop evidence prefixes under `C:\wiri-dev\evidence`:

- Original baseline: `floating-height-red-20261029-035435-c2d0d576`.
- Initial 16-test GREEN: `floating-height-green-20261029-041453-8ceb8938`.
- Nineteen-test GREEN: `floating-height-followup-green-20261029-042926-124e068e`.

### Floating height routing checkpoint: 69e0eb7

The next actual baseline passed both typed-wire controls but failed both common-handler
focus assertions; the transfer group passed its unchanged-list control and failed
changed-list A→B→A invalidation (400 pixels instead of 600). All original 19 tests
still passed: the combined baseline was **22 pass / 3 fail**.

The correction suppresses common-handler pre-focus for explicit floating height
preset targets and refreshes remembered preset lists at four transfer completion
boundaries. Unchanged lists retain their index; changed lists invalidate it even
when no height cycle occurs at the intermediate workspace.

The qualified routing run finished **2026-10-29 04:53:16 UTC**, with
`source_qualified=true`, no error and all **14 required gates returning zero**.
It passed **25/25 height tests** (21 engine and four IPC), all 20 backend-message
tests, seven existing explicit-focus controls and five explicit-width controls.
The full suite passed **2,066 tests**: 2,045 library, one daemon and 20 CLI tests,
with zero failures, the one known ignored StatusBar documentation test and the
separate graphics test filtered out. Warning-denied release all-target checking
and the release build passed.

The four IPC cases are composition evidence: two normalize positive-ID
typed requests, and two exercise the common handler with negative model handles.
They establish neither typed end-to-end delivery to a real HWND nor native
foreground preservation. The later owned native run below qualifies the selected
floating behavior at actual 96 DPI. At this checkpoint the tiled sole/tabbed
fill-view approximation was still open; the later source correction is recorded
below. Both height rows (A54/A75) remain partial for remaining lifecycle and
native tiled-height/mixed-DPI qualification.

All **195 pinned inputs** (189 compile inputs, four support files and two read
dependencies) passed integrity checks. Root imported exactly the seven tested
formatted files; the completed local import report matches all 195 inputs:
**64 byte-identical / 131 differing only by CRLF normalization**. Source commit
`69e0eb7` saves this qualified result.

test-laptop evidence prefixes under `C:\wiri-dev\evidence`:

- Routing RED: `floating-height-routing-red-20261029-043931-6100d922`.
- Routing GREEN and local import report: `floating-height-routing-green-20261029-044801-e031d0de`.
- Separate graphics and immutable freeze: `task19-graphics-freeze-20261029-050046-7d204f70`.

The separate graphics run passed its **one real BMP screenshot test**, with
`no_display_skip=false`, exit zero, no error and verified source integrity. The
new immutable graph contains 245 unique files; the manifest records 189 source,
four support and two read dependencies, 53 scripts, two binaries and the runner
(the categories overlap). Its full manifest SHA256 is
`C12DD3B9179F496BB0D919AC329E0084A4719A740F48C3D6A0B804FE286AEEA6`;
the graphics proof SHA256 is
`1961DABFD961891C788D83BF7E2B77C998587055F05F0D50F86EE8798FFC308B`.

### Owned native floating height: Task19 R3

The focused run `resume-focused-task19-height-r3-20261029-051427-c131cbed`
finished **2026-10-29 05:15:21 UTC**, passing **14/14 checks** and all **38
native/IPC observations**, with **12 SHA256-verified artifacts**. It used the
unchanged `69e0eb7` source and qualified binaries in a private composed graph;
its composition manifest SHA256 is
`8950BF796ECD0598C14A338CA12BD5E3EF6307869D611DDC987F76FD178184EB`.

The actual output was **96 DPI**, with a **1,366 × 728** working area.
Checks cover current-window forward/back order and wrap, proportional height
(0.4 resolves to **291 px**), refresh and same-list reload retention,
changed-list reload invalidation, typed inactive-target forward/back actions
preserving foreground, and same/different-list workspace transfer lifecycle.
Geometry is checked through independent native frame and IPC observations.
The single cleanup record confirms all owned openings finished, no live owned
HWNDs, daemon exit, no forced stop and no errors. Runner exit is zero, with
`error=null` and `post_run_graph_error=null`.

The earlier R2 attempt stopped at its startup focus precondition, before any
height observation; owned cleanup passed. Its single explicit focus request
arrived within the 2,500 ms `open-focused=false` admission grace, after which
the admission guard restored the previous foreground window. R3 waits until
both owned managed forms have remained stable for three seconds, then sends
the same single `FocusWindow` request. This fixture correction does not fix or
qualify explicit focus during admission grace; that remains a separate queued
regression. The prelaunch refresh request's adjacent `data` envelope correction
also remains recorded separately from product changes.

Root verified all 12 artifact hashes and reviewed the two saved visible-source
PNGs: the initial 250 px and final 300 px source windows are bounded and readable.
The separate `task19-native-r3-root-review.json` records this limited manual
review. The original phase's `PENDING` manual-review field is preserved, and
manual review adds no automated gate. Intermediate and hidden-target geometry
is supported by the automated observations, not those two screenshots.

This is actual 96-DPI floating evidence, not mixed-DPI hardware qualification,
a tiled-height correction, an admission-focus fix, a performance run or a new
full desktop cycle. Totals remain **303 done / 93 partial / 89 N/A**; A54/A75
remain partial, and the failed full R3 desktop cycle remains failed.

### Floating width list lifecycle

The baseline `floating-width-list-red-20261029-051646-382e71bf` completed with
two semantic failures and two passing controls; all 25 height controls passed.
After changing presets from A `[900, 300, 600]` to B `[700, 200, 500]` and back
without cycling on B, both reload and workspace transfer selected **300 px
instead of 900 px**. Pinned niri `tile.rs:229-235` invalidates remembered floating
preset indices when their effective logical list changes.

Checkpoint `351065a` remembers each float's effective width list and invalidates
its index at the existing reload and transfer reconciliation boundaries.
Unchanged lists retain their indices. The correction adds no frame hook and
leaves width resolution and placement arithmetic unchanged.

The GREEN run `floating-width-list-green-20261029-052800-5ccfdaea` finished
**2026-10-29 05:33:16 UTC**, with **15/15 source gates** passing and
`source_qualified=true`, `error=null`. All four width regressions, 25 height
tests, 20 backend-message tests, seven explicit-focus tests and five
explicit-width tests passed. The full suite passed **2,070 tests**
(2,049 library, one daemon and 20 CLI), with one existing ignored doctest and
the graphics test excluded. Warnings-denied all-target checking, formatting and
the release build passed.

All **196 pinned inputs** (190 compile, four support, two read dependencies)
passed final integrity checks. Root imported exactly eight tested formatted
files and preserved the other 188 inputs. The complete local comparison found
65 byte-identical inputs and 131 differing only by CRLF normalization.
The finished metadata SHA256 is
`C62130D1E8472E5150AD78B37318C8716E1AFA08440B3A6F45A32D325C2CB248`;
the tested source manifest SHA256 is
`8EADBE2F6DD6C1E98AC5367ECBF85A5EA101D871CF81D393799B3B99CF6C86AD`.

No new graphics, native width, performance or complete desktop-cycle result is
claimed for this source checkpoint. Earlier native-height evidence remains bound
to `69e0eb7`. This repairs behavior already classified done; totals remain
**303 done / 93 partial / 89 N/A**. At this width checkpoint, tiled sole/tabbed
height correction and actual mixed-DPI hardware qualification were still open.

### Tiled height ownership and resize

Checkpoint `1cb2a25` honors direct and preset fixed/proportional heights in sole
and tabbed columns, leaving unused space below requests while Auto fills the view.
A new requested-height owner preserves the other tiles' rendered height ratios
as weights and clears previous owners and rule fallbacks; existing-owner edits
retain weights. Tabbed reset clears every tab override, while stacked reset is
target-local. Hidden-tab minima, min/max precedence, border conversion and tab
indicator reservation are preserved. Legacy Grow/Shrink with a requested-height
owner uses canonical proportional adjustment; the Auto-only weight path is
unchanged. Height set/reset/preset applies layout without activating a window or
changing `last_activated`; other layout callers retain their activation behavior.

The original `tiled-height-red-20261029-054323-fad30051` had **16 semantic
failures and two passing Auto controls**. The candidate diagnostic
`tiled-height-candidate-red-20261029-061516-4265a163` reached all 18 expected
geometries, but 16 cases then failed activation guards. Added Grow/Shrink cases
remained `[300, 600]` after a direct 300 px fixed request; the third reached correct geometry
(`y=26`, height 418 px) before its activation guard failed. The candidate restored
its three source files to the original RED baseline and stayed source-unqualified.
Width-list 4/4 and floating-height 25/25 controls passed in both diagnostics.

The final run `tiled-height-green-20261029-062434-26f7fe53` finished
**2026-10-29 06:29:55 UTC**, with `source_qualified=true`, `error=null` and all
**18 source gates returning zero**. All **18 tiled-height cases**, **three
follow-ups**, **50 height-rule controls**, four width-list tests, 25 floating-height
tests (including four IPC and two transfer cases), 20 backend-message tests, seven
explicit-focus tests and five explicit-width tests passed. The full suite passed
**2,091 tests**: 2,070 library, one daemon and 20 CLI, with no failures, the one
known ignored StatusBar doctest and the separate BMP graphics test excluded.
Warnings-denied all-target checking, formatting and the release build passed.

All **197 inputs** (191 compile, four support and two read dependencies) passed
integrity checks. The guarded four-file import preserved all 193 other inputs;
the complete local comparison found 66 byte-identical and 131 CRLF-only matches.
Root matched the downloaded hashes of all 26 proof artifacts. Metadata SHA256:
`498202F99BA33088E3D9705F80A9CC4B4BA4EEE391DA65EBD68CE490789FA4DE`;
tested source-manifest SHA256:
`AE2B121CCB47FBEE2135F7309E686665457B3C35074BD8AF13D4728FE9BE8CB3`.

This is source qualification, including synthetic scale/border geometry. It adds
no graphics, native tiled-height, performance or full desktop-cycle result.
At this checkpoint, request retention under limits/rule changes remained
unqualified. The later durability diagnostic and correction are recorded below;
its three same-config reload controls passed before the correction. Native 14/14
remains bound to `69e0eb7`, and full R3 remains
failed. A54/A75 stay partial; totals stay **303 done / 93 partial / 89 N/A**,
**303/396 applicable (76.5%)**.


### Tiled height request durability

The diagnostic `tiled-height-durability-red-20261029-064329-ad38f975` finished
**2026-10-29 06:46:29 UTC** with **three passing same-config reload controls**
(sole, tabbed and stacked Fixed300) and **one semantic failure**. The public native
minimum-width callback changed a 300 px request to 900 px before reload. All 50
prior controls (tiled18, inline3, width4 and height25), warnings-denied all-target
checking and final integrity passed. This establishes a width-constraint refresh
defect, not a same-config reload defect.

Checkpoint `3d7c8f6` changes only `note_window_min_width`: its existing
width-limit mutation now calls `sync_tile_limits(false)`. The generic
`sync_min_widths` path retains `true`, leaving generic rule/config synchronization
unchanged. No ownership normalization or preset arithmetic changes.

The GREEN run `tiled-height-durability-green-20261029-065609-0fbfb61f` finished
**2026-10-29 07:01:29 UTC**, with
`source_qualified=true`, `error=null`, **19 source gates**
and the release build passing. All four durability cases and prior focused
controls passed. The full suite passed **2,095 tests**
(2,074 library, one daemon and 20 CLI), with the one known ignored
StatusBar doctest and the separate BMP test excluded. The guarded two-file import
verified all 197 inputs and preserved 195 others: 66 byte-identical and 131
CRLF-only matches. Root matched all 27 downloaded proof artifacts against their
remote hashes. Metadata SHA256:
`DD966CACA478726522311A9D30D737328A71EC79EE19E6F8276A45366015D07F`;
source-manifest SHA256:
`20341AC0690DFC923882D929FFBD8D116205C80A502F2C72E8A49B8589B6B8E6`.

This adds source qualification only. Native tiled-height/mixed-DPI, performance
and a complete desktop cycle remain unqualified; native14/14 stays bound to
`69e0eb7`, and full R3 remains failed. A54/A75 stay partial; totals remain
**303 done / 93 partial / 89 N/A**, **303/396 applicable (76.5%)**.

### Tiled height preset-list and constraint lifecycle

The diagnostic `tiled-height-lifecycle-red-20261029-120151-2ef7c161` finished
**2026-10-29 12:04:56 UTC**, with **seven semantic failures and two passing
controls**: list lifecycle was 1 pass / 4 fail and rule/admission reconciliation
was 1 pass / 3 fail. All **54 existing controls** (tiled18, durability4,
inline3, width4 and height25), warnings-denied all-target checking and integrity
passed. The new failures reached geometry or metadata assertions, without an
activation-guard failure.

Checkpoint `381ce11` captures the old effective per-output/workspace
height list and rendered column heights before publishing configuration changes.
A changed list converts heights to Auto using the old apparent ratios, clears
preset metadata and removes opening-height fallbacks; A-to-B-to-A therefore starts
fresh. An unchanged effective output override retains its index despite a changed
global list. The generic constraint refresh now preserves existing height
requests, including while rules change or a new window is admitted, and still
fills missing opening defaults. Limit clamping does not erase the stored request.
This expands the prior single-caller durability fix through the reviewed three
production files; the fourth changed source file contains the frozen 31 tests.

The GREEN run `tiled-height-lifecycle-green-20261029-121556-ea924869` finished **2026-10-29 12:21:25 UTC**, with
`source_qualified=true`, `error=null`, all **21 source gates** and the release
build passing. The five list cases, four reconciliation cases and prior focused
controls passed. The full suite passed **2,104 tests** (2,083 library, one daemon
and 20 CLI), with the one known ignored StatusBar doctest and the separate BMP
test excluded. The guarded four-file import verified all **197 inputs** and
preserved **193 others**: 66 byte-identical and
131 CRLF-only matches. Root matched all 29
downloaded proof artifacts against their remote hashes. Metadata SHA256:
`9429ECCEAEB87BEB185DADCBF9A9032C3037DC5FFD04F2D4BAC275B2C954BFBB`; source-manifest SHA256:
`FDBE1E4B645BE6FFD95ACF2448A29A21690BE64DE0BC6479E86806AE9FAE06E9`.

That GREEN added source qualification only. Native tiled-height/mixed-DPI,
performance and a complete desktop cycle were not yet qualified at that stage;
the earlier native 14/14 remains
bound to `69e0eb7` and full R3 remains failed. A54/A75 stay partial, with totals
unchanged: **303 done / 93 partial / 89 N/A**, **303/396 applicable (76.5%)**.

## Owned native tiled-height lifecycle

The separate owned run at source `381ce11` passed **21/21 native checks**,
with **34 stable native/IPC observations** and **22 referenced artifacts**, at
actual **96 DPI**. It finished **2026-10-29 12:38:43 UTC**. The two owned forms
exercise sole fixed/proportional heights and preset order/wrapping; stacked
allocation and owner takeover; tabbed shared heights, inactive-target changes and
reset; and retained/changed effective-list reloads, including an opening default.
The source stayed foreground during the checked actions. Cleanup finished all
owned openings, removed the owned HWNDs and exited the daemon without forced
stop or cleanup errors. Hidden tab bounds remain diagnostic; the selected visible
window supplies the DWM/IPC height oracle.

The observed desktop/work area was **1366×768/1366×728**: 40% resolved to 291 px;
the stack changed from 300/428 to 428/300 on explicit owner takeover.

The run uses a **247-file source/bin base** and **249-file composition**, bound to
the source checkpoint with 21 gates and 2,104 tests and its separate real BMP
graphics pass.
Root verified **32 downloaded files** by SHA/length before and after transfer,
both complete graphs and all 22 artifact references. Root also viewed both
start/end PNGs: source 300 with blank area below, then source filling 728 after
tabbed reset, with consistent left/width and the 40 px taskbar outside. This limited
manual PASS is a separate sidecar; the phase's original PENDING value remains and
no automatic gate was added. Intermediate behavior is supported by the 34
native/IPC observations. Proof prefix:
`C:\wiri-dev\evidence\resume-focused-tiled-height-20261029-123749-c0648709`.
Metadata SHA256:
`8196BBDC32A54EEEC3FB205F1EC5FCE149BBC088005EA253C188DE7F270F4526`;
composition SHA256:
`6B411A543ECB81F1224E5285836B2BF49A18380E1800723C83A926A0BE030A23`.

This is bounded current-source 96-DPI evidence. Physical mixed-DPI, other
workspace/output and rule-limit routes, admission-focus correctness and a complete
desktop cycle remain open. The source `69e0eb7` floating 14/14 stays historical;
the failed full R3 cycle is not replaced, and this is not a performance result.
A54/A75 remain partial; totals stay **303 done / 93 partial / 89 N/A**.

## Owned target-acknowledgement performance

A separate source-pinned run at `381ce11` finished **2026-10-29 13:04:39 UTC**
with **10/10 valid alternating maximize-column transitions** on the owned target
at 96 DPI. Root verified all **14 downloads** by SHA/length before and after
transfer and the complete **247-file base / 253-file composition**. Root and an
independent reviewer checked all ten raw QPC/geometry samples and all 80 accepted
input events.

The observer records target UI-thread `WM_WINDOWPOSCHANGED` entry and immediate
raw rectangle read completion from the actual native `SendInput` call, with
collector wake recorded separately. These include target-thread delivery; they
do not measure native commit, rendered-frame presentation or engine-only latency.
Cross-thread ordering retains at least one QPC tick of uncertainty.

| Endpoint from native SendInput call | Median | Maximum |
|---|---:|---:|
| Target UI message receipt | 5.8467 ms | 7.5401 ms |
| Target raw rectangle read complete | 5.8476 ms | 7.5408 ms |

Five fresh no-input observer calibration cases passed, including delayed
collector retrieval, cancellation and destruction. The earlier deterministic
state qualification remains **24/24**, separate from these desktop measurements.
The first performance attempt failed its owned typed-IPC readiness precondition,
produced **zero input and zero samples**, and retained 13 diagnostic artifacts.
The R1 line-framing correction then produced the measured run above; the failed
attempt remains preserved.

Cold start was **167.6095 ms**, from immediately before `Process.Start` to the
first completed PID-verified typed `Windows` reply, including bounded readiness
retry and collector scheduling. This does not end at first layout or presentation.
During **30.0297263 s** idle, the retained daemon's observed CPU delta was **0 ms**,
below the process counter's resolution; no CPU upper bound or zero-cost claim
follows. Private memory changed **4.44921875 -> 4.40625 MiB**, working set
**17.83984375 -> 17.828125 MiB**, and threads **15 -> 14**.
The daemon used `--no-tray --no-autostart --no-startup-overlay` and a private
config. There were **27 total managed windows** across all 38 typed `Windows`
replies, with two owned forms in a private workspace. Their ordinary UI process
was outside the daemon CPU measurement; its two listeners remained attached but
unarmed, with no observer sampling or IPC during idle. These are endpoint
observations, not memory-leak or animation-cost qualification.

Cleanup released both listeners, finished UI/worker calls, removed all owned
HWNDs and exited the daemon without forced stop or errors. Proof prefix:
`C:\wiri-dev\evidence\target-ack-perf-r3-20261029-130330-98348f11`.
Metadata SHA256:
`185B6DEB3C476C850B82C21E9CC43F52563D6F72A1ABAAC78C4EC744255CBD3D`;
composition SHA256:
`10813DC6F99F67E314C525216369E33DC5BB8D4979E4C7859D21AE6ABB0AC0F4`.

This is one bounded 96-DPI acknowledgement measurement, with no historical
speedup comparison or 16 ms/frame certification. Animated presentation,
focus/cursor acknowledgement, mixed-DPI hardware and the complete desktop cycle
remain open. The earlier full R3 cycle remains failed, and no parity status
changes: **303 done / 93 partial / 89 N/A**.

## Explicit focus during recent admission

Source `75fd0f3` fixes an opening-focus race: after `open-focused=false`, an
explicit focus request left the admission guard active, so the subsequent
foreground report returned focus to the previous window. Explicit selection now
clears only the resolved target's guard. Unsolicited focus and unknown targets
retain protection. Both floating and tiled selection use the shared consumer.

The expanded baseline observed **two semantic failures / two controls passed**;
all four cases pass after the fix. test-laptop finished **24/24 source checks,
2,108 Rust tests and both release builds** at 14:00:36 UTC. The full count is
2,087 library + one daemon + 20 CLI tests; the known StatusBar doctest remains
ignored and the BMP test ran separately. Root verified all 43 downloads and the
247/248-file graphs before and after collection, then imported exactly three
tested files while preserving the other 195 inputs.

A new real BMP test passed without a display skip at 2026-10-29T14:53:20.9474367Z.
Root verified its four artifacts, the 248 files in the qualified source snapshot
and all 251 files in the new frozen copy. That copy contains the new two binaries and three
test executables; the qualification snapshot's inherited old binaries were
replaced when freezing. Graphics proof prefix: `recent-admission-focus-graphics-freeze-20261029-145311-4a750a53`.
Source metadata SHA256: `00E52902E6A126EF6FF3F770C42CF47FAE978FF74967FEC799F8D057088C657A`.

The initial GREEN wrapper stopped before feature gates because its `Cargo`
function shadowed native `cargo`; the corrected wrapper invokes `cargo.exe`.
The first collector rejected a PowerShell nested-array comparison despite
matching binary records; a fresh corrected collection passed. Both diagnostic
failures remain preserved and are not semantic RED results.

Native admission-focus verification is pending for this source. Earlier native
height and performance results remain bound to `381ce11`; physical mixed-DPI
and the full desktop cycle remain open. The failed full R3 is preserved.
All **485 feature/status pairs** remain unchanged: **303/396 applicable done
(76.5%), 93 partial, 89 N/A**. Eight Automation workers returned reports; their
candidates remain subject to source review and executable qualification.
