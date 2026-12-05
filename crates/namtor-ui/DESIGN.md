# Nam-tor UI Design System

This document defines the visual and interaction language for the Nam-tor management UI (`namtor-ui`). The app is GTK4 + `libadwaita` and follows the GNOME Human Interface Guidelines (HIG) because that is libadwaita's design language — not because the app is GNOME-only. It has no GNOME-specific runtime dependency and ships as the single, desktop-neutral UI.

## 0. Research Log

- **GNOME HIG**: Studied official GNOME HIG patterns for adaptive navigation, particularly `AdwViewSwitcher` / `AdwViewSwitcherBar` for settings applications
- **libadwaita patterns**: Analyzed GNOME Settings, Boxes, and other libadwaita applications for three-destination patterns with drill-down enrollment flows
- **Existing project patterns**: Built upon the v3 enrollment state machine from task 7 (Setup → Capturing → Stopped → Reviewing → Saving → Error)

## 1. Design Philosophy

- **Native & Seamless**: Use Adwaita components strictly. Avoid custom "brand" styles that clash with the host desktop.
- **Adaptive First**: The UI adapts to available space — narrow windows (< 600px) use a bottom switcher bar; wide windows (≥ 600px) use a title-bar switcher.
- **Atomic Interaction**: Every operation (enrollment, deletion, etc.) must have a clear start, progress, and resolution state.
- **Safe by Default**: Biometric data is never surfaced. Feedback is coarse (e.g., "High Quality") to maintain privacy.
- **Resilient**: The UI must remain responsive even if the `org.namtor.Manager` daemon is slow or unavailable.
- **No Custom CSS**: All styling comes from libadwaita defaults. Custom CSS is forbidden.

## 2. Visual Tokens

### 2.1 Typography (Adwaita Scale)
| Role | Adwaita Class | Purpose |
|---|---|---|
| Title | `.title` | Page titles, section headers |
| Heading | `.heading` | Subsection headers |
| Body | (default) | Profile names, status messages |
| Caption | `.caption` | Timestamps, metadata, daemon version |
| Dimmed | `.dim-label` | Secondary information, inactive states |
| Error | `.error` | Critical failures, daemon unavailable |
| Warning | `.warning` | Low quality, needs re-enrollment |
| Success | `.success` | Operation completed successfully |

### 2.2 Spacing & Layout
- **Base Grid**: 8px / 4px.
- **Margins**: 12px for main content windows; 24px for centered recovery pages.
- **Gaps**: 4px for related elements (e.g., within a profile row), 8px for layout blocks.
- **Alignment**: All labels are `halign(Align::Start)` by default.
- **Adaptive Breakpoint**: 600px — below this width, the navigation switches from title-bar switcher to bottom switcher bar.

### 2.3 Components

#### Profile Row
- **Structure**: `[Name (expands)] [Enabled Toggle] [Last Used (dimmed)]`
- **Interaction**: Row is an `AccessibleRole::ListItem`. Toggle controls the active status.
- **No biometric data**: Never show raw scores, embeddings, or template metadata.

#### Recognition Test (Profiles page; issue #51)
- **Container**: one `AdwPreferencesGroup` titled "Test recognition", below
  the profile list and the "Add a profile" group. Present only when at least
  one profile is enrolled.
- **Action row**: "Scan your face once" with a `_Test` button as its
  activatable suffix, and a `GtkSpinner` beside it while a test runs. The
  button is insensitive for the length of the test.
- **Result row** (an `AccessibleRole::Status` region, hidden before the first
  test): a headline and one line of detail, with an icon and a libadwaita
  tone class. "Looking for your face…" while the daemon is looking, then one
  of: "Recognised" / "Not recognised" with
  "Similarity 71 % (accepted from 36 %) · Liveness check passed"; "Not
  recognised" with the liveness failure and **no** number; "No face found";
  "No profile to compare with"; "Camera is busy"; or why the test was not run.
- **Wording**: the number is a *similarity*. It is never called a
  probability, an accuracy or a confidence; `tests/recognition_test.rs`
  checks every string the group can show.
- **Not frozen**: the call takes as long as a login looks at the camera. It
  runs on a worker thread and reports back to the main loop.
- **Not kept**: the daemon answers an unlocked window about its own user
  (spec §8.3). The report goes from the reply into the result row and nowhere
  else; `tests/privacy_scan.rs` holds it to that.

#### Enrollment Capture Page
- **Container**: `AdwPreferencesPage` with five groups (preview, hero, signals, counters, actions).
- **Camera preview** (untitled group, first on the page; issue #47):
  - A `GtkPicture` in a `.card`, 320×180 before the first frame, showing what
    the camera sees: 8-bit grey, at most 320 px on a side, **mirrored**, so
    that the person can centre their face. Refreshed about ten times a
    second, in place: the page is rebuilt on every progress poll and the
    picture is not.
  - A dimmed caption under it saying that the preview is only shown here and
    is not stored. The line is part of the feature, not decoration.
  - On this page only. The stopped, review, saving and error pages have no
    picture, and leaving the capture page drops the last frame.
  - The daemon gives the picture to the connection that started the scan and
    to nobody else (spec §9.1). Here it goes from the reply into the texture
    and nowhere else; `tests/privacy_scan.rs` holds it to that.
- **Hero** (untitled group):
  - Face silhouette in a `.card` frame. It is the scan's verdict, not its
    picture: its tint follows
    `quality_bucket` (high `.success`, medium `.dim-label`, low `.warning`).
  - Guidance headline in `.title-1` — the largest text on the page, because
    it is the only actionable element. Styled from the *typed* guidance and
    the quality bucket, never by matching the translated label.
  - One dimmed line under it saying concretely how to act on the guidance.
  - When the scan is complete the headline becomes "Enrollment complete"
    rather than continuing to ask for more.
- **Scan quality** group — the per-signal breakdown:
  - "Image quality" (`quality_percent`, tinted by `quality_bucket`)
  - "Angle variety" (`diversity_percent`)
  - "Views kept" (`frames_accepted / frames_seen`, or "—" before the first view)
  - "Needs attention" — the signal the guidance token implicates
    (Framing / Lighting / Steadiness / Head angles / Nothing)
- **Views this session** group: distinct Accepted / Seen / Rejected rows.
- **Primary Action**: "Stop and review" (`.suggested-action .pill`), Cancel below it.

#### Enrollment Review Page
- **Container**: `AdwPreferencesPage` with hero, signals and actions groups.
- **Hero**: the same silhouette treatment; headline is the verdict
  ("Ready to save" / "Not ready to save yet") with the daemon's guidance and
  its how-to rendered underneath. The review screen must never drop
  `guidance`.
- **What the scan collected**: Image quality, Angle variety, Needs attention,
  Accepted.
- **Actions**: the accent goes to the action that is actually right — Save
  when `ready_to_save`, Resume otherwise. Discard is `.destructive-action .flat`.

#### Enrollment Setup Page
- **Container**: `AdwPreferencesGroup` with entry field.
- **Content**:
  - Profile name entry (with placeholder "Enter profile name…")
  - Privacy explanation: "Continuous capture mode — frames are analyzed locally, no raw images stored"
- **Primary Action**: Start button

#### Status Banner (Top)
- **Content**: "Daemon {up/down} · Camera {present/absent} · v{version}"
- **Style**: `AdwBanner` with `.dim-label .caption`
- **Placement**: Top of content area, below header bar

#### Error / Recovery Page
- **Layout**: Centered `AdwStatusPage` (icon: `dialog-error-symbolic`).
- **Structure**: Title (Error) → Detail (Symptom) → Recovery Steps (Bullet list).
- **Action**: Clear "Retry" or "Recovery" button providing specific actions.

#### Offline State
- **Layout**: `AdwStatusPage` with `computer-fail-symbolic` or `network-offline-symbolic`.
- **Content**: "Cannot reach the Nam-tor daemon" + detail + recovery steps.
- **Action**: "Retry" button re-attempts D-Bus connection.
- **Never show**: Empty unexplained space, disabled controls without explanation.

## 3. Navigation Architecture

### 3.1 Three Destinations (Settings Shell)

The main settings window has exactly three destinations, managed by an `AdwViewStack`:

| Destination | Icon | Purpose | Default |
|---|---|---|---|
| **Profiles** | `system-users-symbolic` | Manage enrolled face profiles | Yes |
| **Authentication** | `authenticator-symbolic` | PAM service toggles, protection status | No |
| **System** | `emblem-system-symbolic` | Daemon status, camera info, about | No |

### 3.2 Adaptive Navigation Pattern

```
Wide (≥ 600px):
┌─────────────────────────────────────┐
│  [≡] Nam-tor — {Destination}   [?] │ ← HeaderBar with AdwViewSwitcher
├─────────────────────────────────────┤
│                                     │
│           ViewStack Content         │
│                                     │
└─────────────────────────────────────┘

Narrow (< 600px):
┌─────────────────────────────────────┐
│  [≡] Nam-tor            [?]         │ ← HeaderBar (no switcher)
├─────────────────────────────────────┤
│                                     │
│           ViewStack Content         │
│                                     │
├─────────────────────────────────────┤
│ [Profiles] [Authentication] [System]│ ← AdwViewSwitcherBar (bottom)
└─────────────────────────────────────┘
```

**Implementation**:
- `AdwViewStack` holds the three destination pages
- `AdwViewSwitcher` in header bar for wide windows
- `AdwViewSwitcherBar` at bottom for narrow windows
- `AdwBreakpoint` at 600px switches between them
- Window title updates to match active destination

### 3.3 Enrollment Navigation (NavigationView)

The enrollment flow uses `AdwNavigationView` for drill-down navigation:

```
Setup Page → Capture Page → Review Page
   ↑            ↑              ↑
   │            │              │
   └────────────┴──────────────┘
        Back navigation (swipe, button)
```

**Pages**:
1. **Setup**: Enter name, privacy notice, Start button
2. **Capture**: Live progress, guidance, Stop button
3. **Review**: Summary, Save/Resume/Discard buttons

**Back Navigation**:
- Back button in header (automatic via `AdwNavigationPage`)
- Swipe-right gesture on touch devices
- Esc key on keyboard

### 3.4 State Machine & Transitions

| State | Trigger | Visual Representation |
|---|---|---|
| **Connecting** | App start, Retry | Gate page "Connecting…" with a spinner, nothing to press |
| **Authenticating** | Connected; the password dialog is up | Gate page "Waiting for authentication…" |
| **Ready** | Unlocked | Profile list rendered; status banner "up" |
| **Locked** | Unlock refused; or the daemon was restarted and answers `Challenge` | Gate page "Locked" with Unlock (same connection) |
| **No dialog** | Nobody could be asked for the password | Gate page with the daemon's reason, what to do, Try Again |
| **Other version** | The daemon lacks an interface this app needs | Gate page with the restart command, Retry |
| **Unreachable**| D-Bus timeout/error | Gate page with retry action (no list) |
| **Enrolling: Setup** | User clicks "Enroll" | Setup page with name entry |
| **Enrolling: Capturing** | Start clicked | Capture page with progress, Stop button |
| **Enrolling: Stopped** | Stop clicked, or the daemon paused an unwatched scan | Stopped page with Review/Resume/Cancel; a paused scan says why |
| **Enrolling: Saving** | Save clicked | Spinner overlay, "Saving…" |
| **Enrolling: Error** | Operation failed | Error banner with retry/dismiss |

## 4. Header Bar Conventions

Every page has a consistent header bar with:

- **Window title**: Matches the active destination ("Profiles", "Authentication", "System") or enrollment page ("Enroll Face")
- **One primary action per state**:
  - Profiles: Enroll button (when idle)
  - Capture: Stop button (during enrollment)
  - Review: Save button (primary), Discard (destructive in menu)
  - Offline: Retry button
- **No clutter**: Secondary actions go in menus (kebab menu `view-more-symbolic`)

## 5. Accessibility

- **Accessible roles**: Every control must have a meaningful `accessible_role` (e.g., `ListItem`, `Checkbox`, `Alert`, `Button`).
- **Accessible names**: All navigation controls have `tooltip-text` or `aria-label` for screen readers.
- **Keyboard navigation**: Logical tab traversal (Top → Bottom, Left → Right). Mnemonics on primary actions (`_Start`, `_Stop`, `_Save`).
- **Focus indicators**: libadwaita default focus rings are preserved (no custom CSS to remove them).
- **Screen reader announcements**: Error messages use `Alert` role; progress updates use `StatusBar` role.
- **High contrast**: All text meets WCAG AA contrast ratios (libadwaita default palette ensures this).

## 6. Loading / Offline / Error States

### 6.1 Loading State
- **When**: Daemon connection in progress, profile list fetching
- **Visual**: `AdwStatusPage` with `spinner` icon and "Loading…" text
- **Never**: Empty unexplained space, disabled controls without explanation

### 6.2 Offline State (Daemon Unavailable)
- **When**: D-Bus connection fails, daemon crashes
- **Visual**: `AdwStatusPage` with `computer-fail-symbolic` icon
- **Title**: "Cannot reach the Nam-tor daemon"
- **Detail**: Technical error (e.g., "Connection refused")
- **Recovery**: Bullet list of steps (start daemon, check logs, reinstall)
- **Action**: "Retry" button re-attempts connection
- **Never**: Show the profile list with disabled controls, show empty space

### 6.2a Gate pages and waiting for the daemon (issues #45, #58, #60)
The pages that stand in for the whole app are built by `Shell` and put on
all three destinations: `show_connecting`, `show_authenticating`,
`show_locked`, `show_locked_again`, `show_unlock_unavailable`,
`show_unlock_waiting`, `show_version_mismatch`, `show_offline`. A page for
something under way has a spinner and no button; every other one has exactly
one button, which unlocks the connection there is or connects again.

- **Nothing that waits for the daemon runs on the GTK thread.** Connecting,
  unlocking, every action behind a button, the scan's progress poll and its
  preview are made on a worker thread and come back through the main loop
  (`app.rs`, module docs). The window is presented before the daemon has
  been contacted.
- **One action at a time.** While one is out, presses do nothing; after
  250 ms the controls are visibly off (`Shell::set_busy`) until it is back.
  Shorter than that nothing changes on screen, so a click does not flicker.
- **A password dialog only when somebody asked for it**: at start, and from
  Retry, Unlock and Try Again. A window the daemon has forgotten shows
  "Locked" and waits for the button.
- **The app keeps its own time** for a progress poll (10 s) and a
  recognition test (15 s); the connection itself gives up on any call after
  150 s (`namtor_client::dbus_client::METHOD_TIMEOUT`), which outlasts the
  120 s the daemon gives a password dialog.

### 6.3 Error State (Recoverable)
- **When**: Enrollment fails, polkit denied, low diversity
- **Visual**: `AdwBanner` at top of content area (`.error` class)
- **Title**: Error title (e.g., "Enrollment failed")
- **Detail**: Brief explanation
- **Recovery**: One actionable step or "Retry" button
- **Dismiss**: Errors can be dismissed; offline state cannot

### 6.4 Empty State (No Profiles)
- **When**: Zero profiles enrolled
- **Visual**: `AdwStatusPage` with `list-add-symbolic` icon
- **Title**: "No profiles enrolled yet"
- **Detail**: "Enroll your face to get started"
- **Action**: "Enroll Face" button
- **Never**: Show an empty list with no explanation

## 7. Keyboard Order

Tab traversal follows visual order:

1. Header bar controls (left to right)
2. Status banner (if present)
3. Main content (top to bottom)
4. Bottom switcher bar (if present, left to right)
5. Window controls

**Mnemonics**:
- `_Enroll` (Setup page Start button)
- `_Stop` (Capture page Stop button)
- `_Save` (Review page Save button)
- `_Retry` (Offline/Retry button)
- `_Discard` (Review page Discard action)

## 8. No Custom CSS

**Policy**: All styling comes from libadwaita defaults. Custom CSS is forbidden because:

1. It breaks consistency with the host desktop
2. It requires maintenance across libadwaita versions
3. It can interfere with accessibility (high contrast, large text modes)
4. libadwaita's default palette already meets WCAG AA

**Allowed**:
- Adding/removing libadwaita CSS classes (e.g., `.error`, `.warning`, `.dim-label`)
- Using libadwaita's built-in components (`AdwStatusPage`, `AdwBanner`, `AdwPreferencesPage`)

**Forbidden**:
- `style.css` files with custom rules
- Inline `css_classes` that invent new design tokens
- Overriding libadwaita variables (e.g., `--accent-color`)

## 9. Component Primitives

### 9.1 Shell (`shell.rs`)
- Owns `AdwApplicationWindow` with `AdwToolbarView`
- Contains `AdwViewStack` with three pages
- Manages `AdwBreakpoint` for adaptive switching
- Provides `set_destination()` and `active_destination()` methods

### 9.2 Navigation
The shell owns the single `AdwNavigationView`; the enrollment and review
sub-pages are pushed onto it via `Shell::push_subpage()` / `pop_subpage()`.
Each sub-page carries its own `AdwToolbarView` + `AdwHeaderBar`, because
`AdwNavigationView` does not supply one.

There is exactly **one** enrollment rendering path. An earlier
`navigation.rs` built a second, divergent set of capture and review widgets
that no production code ever reached; it was removed rather than kept in
sync. `AppController` renders through the components below.

### 9.3 Enrollment Components (`components/enrollment.rs`, `components/review.rs`)
- `EnrollmentViewComponent::render(None, …)`: name entry, privacy notice, Start
- `EnrollmentViewComponent::render(Some(view), …)`: the capture page above
- `EnrollmentViewComponent::render_stopped(…)`: stopped summary + Review/Resume/Cancel,
  and why the scan stopped when the daemon paused it (issue #57)
- `ReviewViewComponent::render(…)`: the review page above

### 9.3a Camera Preview (`components/preview.rs`)
`CameraPreview` (the picture and its caption, built once per enrollment
component) and `mirrored_rgb()` (grey frame to mirrored RGB bytes). The only
place in the app that handles a picture.

### 9.3b Scan Feedback (`components/scan_feedback.rs`)
Shared building blocks for both scan pages: `silhouette()`, `hero()` /
`hero_with()`, `meter_row()`, `count_row()`, `attention_row()`. Keeping them
in one module is what stops the capture and review screens from drifting
apart again.

### 9.3c Recognition Test (`components/recognition_test.rs`)
`RecognitionTestView` (the group, built once per window and kept across
renders of the Profiles page) and `summarize`, the pure function from a
test's outcome to the two lines shown for it.

### 9.4 Profile List (`components/profile_list.rs`)
- `ProfileListView`: Renders `PresenterModel.profiles` as rows
- Each row: name, enabled toggle, last-used timestamp
- Empty state: `AdwStatusPage` with "No profiles" message

### 9.5 PAM Services (`components/pam_services.rs`)
- Renders `PresenterModel.pam_services` as toggle rows
- Compatibility badges: Safe (green), Risky (orange), Unsupported (greyed out)
- High-impact confirmation dialog for risky enables

### 9.6 Recovery (`components/recovery.rs`)
- `RecoveryView`: Full-page error with recovery steps
- Used for daemon-unreachable, polkit-denied, service-not-registered

## 10. Evidence

### 10.1 Shell Tree (`docs/evidence/enrollment-redesign/09-shell-tree.txt`)
Text output enumerating destination titles and enrollment route.

### 10.2 Offline State (`docs/evidence/enrollment-redesign/09-shell-offline.txt`)
Text output showing offline state rendering (status page, retry action).