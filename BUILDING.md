# Building Wisp plugins

Wisp can load optional plugins from its data folder. A plugin describes what to show and Wisp draws it. Official plugins ship as separate packages:

- `focus-timer@wisp` puts a countdown on the built-in clock and in Now.
- `media@wisp` shows media controls as a dock section. It runs its own small process.
- `tray-list@wisp` shows hidden tray icons as a labelled list instead of a grid.
- `labelled-icons@wisp` shows one labelled dock button for each window instead of one for each app.

The last two only change how Wisp draws parts it already has. They are a manifest with no executable.

## Install and enable a plugin

Build or obtain a package folder named for its ID. Copy it into the `plugins` folder under the Wisp data directory. From a [Wisp](https://github.com/SumirSeth/wisp) checkout, this example installs a media package to the stable channel.

```powershell
.\scripts\install-plugin.ps1 -Package .\dist\media@wisp -DataDirectory "$env:APPDATA\wisp"
```

For Nightly, use the Nightly data directory (`wisp-nightly`). The script leaves an existing package in place. To replace a package, disable it, quit Wisp, remove or move its old folder, and install the new one.

Open **Settings > Plugins** and turn on the package. **Open plugins folder** creates the folder if needed and opens it in Explorer. You can also set the package's ID to `true` under `[plugins]` in `config.toml`. Wisp applies these changes on config reload. Set the value to `false` or remove the entry to disable the plugin.

Start a fresh Wisp instance with `--no-plugins` to skip all plugins for that run. For isolated testing, use the `launcher_demo` example with a separate `APPDATA` and configure `wisp-demo` with `hide_taskbar = false` and `check_for_updates = false`.

A dock section starts at the end of the order when its ID has no saved position. Drag it like a built-in section, or add its ID to `dock_order` at the root of the config. Wisp saves well-formed plugin IDs even if their package is absent or their view is hidden. A hidden section takes no space and adds no gap.

## Package format

A package contributes one extension. A dock section names its executable:

```toml
id = "media@wisp"
name = "Media"
description = "Media controls for the dock"
api = "0.1"
extension = "dock-section"
executable = "wisp-media.exe"
```

A presenter names a presentation and has no executable:

```toml
id = "tray-list@wisp"
api = "0.1"
extension = "tray-flyout"
presentation = "list"
```

```toml
id = "labelled-icons@wisp"
api = "0.1"
extension = "dock-apps"
presentation = "labelled"
```

The file is named `plugin.toml` and has a 32 KiB limit. For the Settings page, a package may specify a `name` (up to 40 UTF-8 bytes) and a `description` (up to 120 UTF-8 bytes). Both are single-line text without control characters. Settings uses the ID when there is no name. The ID matches the folder name, is at most 48 ASCII bytes, and has the form `name@publisher`. Each half starts with a lowercase letter, ends with a letter or digit, and can contain lowercase letters, digits and hyphens. An executable is a single filename within the package folder. The name before `.exe` can use up to 64 ASCII letters, digits, hyphens and underscores. Windows device names and redirected package paths are rejected.

API 0.x is experimental. Wisp requires an exact match between the manifest version, the version it requests, and the version the companion accepts. A package built for a different version stays hidden. The shared Rust types and frame helpers live in `crates/wisp-plugin-api`.

## Plugin settings

Add up to 12 `[[setting]]` tables to the manifest. Wisp draws the controls in **Settings > Plugins**. Open the gear beside an installed plugin, including when the plugin is off.

```toml
[[setting]]
key = "max-width"
label = "Widest button"
type = "number"
default = 160
min = 50
max = 176
step = 2
unit = "px"
```

Every setting needs a unique key of up to 32 ASCII bytes using lowercase letters, digits or hyphens. Labels are single-line text of up to 40 UTF-8 bytes. Each setting needs a type and a valid default.

| Type | Default and fields |
| --- | --- |
| `toggle` | A boolean |
| `number` | A signed 64-bit integer between the required `min` and `max`. Optional `step` is a positive keyboard or slider increment and defaults to 1. Optional `unit` is single-line text up to 16 bytes. |
| `choice` | A string from `choices`, a list of 2 to 8 `{ value = "a", label = "A" }` entries. Values are unique, nonempty strings up to 256 bytes. Labels follow the setting label limit. |
| `text` | A single-line string. Set `max-length` to the UTF-8 byte limit, up to 256. An empty value is allowed. |

Unknown fields or invalid settings make the package invalid. Choice values and text exclude control characters and line separators.

Wisp saves changes in `config.toml` under `[plugin-settings."labelled-icons@wisp"]` (one table per plugin ID). It writes values that differ from their defaults. **Reset** removes the declared overrides. Removing a plugin in Settings removes its whole table. Unknown keys and invalid saved values are ignored.

Presenters apply settings on config reload. Labelled Icons declares `max-width`, the widest button, which takes precedence over the older top-level `max-width` field. Tray List declares `max-width`, the widest the list grows; it still fits its contents and the screen below that.

For a process plugin with declarations, Wisp sends the full settings snapshot after `initialized` and again when an effective value changes. The snapshot includes defaults. The companion can use it before sending its first view and can publish a new view in response. Settings messages have no reply. Companions with no declarations receive the original API 0.1 messages.

## Clock

An executable plugin can declare an empty `[clock]` table in its manifest.
Wisp gives the clock to the enabled package with the lowest plugin ID among
valid declarations. Only that plugin's face is shown and only it receives
clock input. If the face is cleared or the companion disconnects, Wisp restores
the time and date. The calendar card is still available on hover.

Publish a `ClockView` with a rising revision after initialization. An initial
view with no face leaves the stock clock visible and enables input.
`ClockActivate` delivers a click or signed wheel notches to the companion.
The meaning of the input is independent of the current face. Reply with
`ClockActivated` under the same two-second deadline as a dock action.

## Lifecycle and limits

Wisp looks for enabled packages by ID on a worker. With no plugins enabled, the dock host does no plugin directory I/O and creates no plugin process, pipe, thread or timer. When the dock is disabled, its plugin host stops.

The host creates a byte-mode named pipe and starts the executable in its package folder with `--pipe <name>`. The pipe accepts a local connection from the current user and verifies the connected process ID. The child starts inside a job that permits one process, limits its committed memory to 128 MiB, and kills it when Wisp closes the job. A plugin runs with the user's privileges. Install packages from publishers you trust.

Wisp allows five seconds for startup, handshake and the first view, and two seconds for each action response. A deadline, broken connection, or invalid message clears the view and ends the process. Wisp retries with a delay that doubles from one second up to one minute and resets after a session lasting one minute. A missing or invalid package can be retried on config reload or restart. An idle connection has no heartbeat or polling timer. If a companion hangs while idle, the next request exposes the hang and starts its deadline.

Each contribution has a latest-value mailbox. Its first update posts a window message and further updates replace the pending value until the UI consumes it. The host permits a burst of 16 views and refills that allowance at 32 views per second. The pipe reader and the UI share 16 slots in the worker's input queue. A saturated pipe reader closes the connection. An action that arrives while a previous action is outstanding can be dropped. A stale menu or click request is discarded. Wisp does no plugin I/O on the UI thread or keyboard hook thread.

## Wire format

The pipe carries one frame at a time. A frame starts with a four-byte unsigned little-endian payload length. Valid payloads are 2 to 14,509 bytes. Receivers check the length before reading the body. The first payload byte is the wire version, which is `1` for API 0.1. The second byte is the route. Integer fields are little-endian and unsigned unless specified. Fields occur in the listed order, with no padding. A receiver rejects unknown versions and tags, invalid lengths, missing fields and trailing bytes.

| Route byte | Direction | Fields after the route byte |
| --- | --- | --- |
| 1, initialize | Wisp to companion | Request ID (u64, always 1), plugin ID (text, max 48 bytes) |
| 2, initialized | Companion to Wisp | Request ID (u64) |
| 3, dock view | Companion to Wisp | View revision (u64), presence (byte), optional view |
| 4, activate | Wisp to companion | Request ID (u64), view revision (u64), action (u16) |
| 5, activated | Companion to Wisp | Request ID (u64), accepted (byte) |
| 6, settings | Wisp to companion | Entry count (byte, max 12), then key and value for each entry |
| 20, clock view | Companion to Wisp | Revision (u64), face presence (byte), face if present |
| 21, clock activate | Wisp to companion | Request ID (u64), input tag (byte). Tag 0 is click, tag 1 is scroll followed by nonzero i16 notches. |
| 22, clock activated | Companion to Wisp | Request ID (u64), accepted (byte) |

A clock face carries optional time text (up to 8 UTF-8 bytes), optional caption
(up to 16 bytes), optional progress (u16, 0 to 1000), then an attention boolean.
Each optional field begins with a presence byte. Omitted text falls back to the
system time or date. The bottom dock shows the progress line in place of the
date or caption. A side dock keeps just the first line.

A text field is a u16 byte length followed by UTF-8. Length zero and Unicode control characters are invalid. A boolean or presence byte must be 0 or 1. Request IDs and revisions are nonzero. A companion replies to `initialize` before publishing its first view, even if that view is empty. Revisions increase within a connection. Each reply echoes its request ID. If an action fails or is stale, the companion can reply with `accepted = 0`.

A settings key uses the text format and the manifest's key rules. Each value starts with a tag byte. Tag 0 carries a boolean byte, tag 1 a signed 64-bit integer, and tag 2 a u16 byte length and 0 to 256 UTF-8 bytes. Choice and text both use tag 2. Duplicate keys are rejected.

The codec uses fixed-capacity values and caller-owned buffers. It has no runtime dependencies and is usable from a Rust `no_std` program. Decode accepts one representation of each message and rejects everything outside the schema. Lists have fixed maximum counts and nesting depth. There are no arbitrary objects, strings, recursion or encoded file paths.

## Dock section

A present view carries these fields in order.

1. Tooltip text, up to 384 bytes.
2. Card presence byte, 0 or 1. A card is a title of up to 128 bytes, then a presence byte and an optional second line of up to 128 bytes, a presence byte and an optional app ID of up to 256 bytes, a presence byte and an optional image, and an action. An image is one byte for its side, from 1 to 64 pixels, then that many rows of RGB bytes. It is opaque.
3. One-byte button count, from 1 to 3.
4. The buttons, in dock order. Each has an icon followed by an action. Icon byte 0 is Music, 1 is Play, 2 is Pause, 4 is Previous, 5 is Next, and 3 carries an additional app ID text field of up to 256 bytes. Wisp uses the app icon if it is already available, and uses Music as a fallback.
5. One-byte menu item count, from 0 to 6.
6. The menu items, in display order. Each has label text of up to 80 bytes followed by a nonempty action.

An action byte of 0 means no action and is allowed only on buttons. Byte 1 opens Wisp's Now surface. Byte 2 carries a u16 command number to send back through the activate route. Wisp determines the placement, color, hit rectangles and tooltips for each button and draws the menu. The card comes first: the image with rounded corners, the title, and the second line in a quieter color, cut short with an ellipsis. Its width is fixed, so the dock does not move when the text changes. Without an image the card shows the app icon, then a note. On a side dock only the image fits, and the buttons run down the dock. A view with presence 0 hides the section. When space is tight, Wisp gives room to its built-in controls and one app before placing optional sections.

The media companion reads the current Windows media session. It listens for changes to the current session, media properties and playback state. When a session is playing or paused, it shows a card with the album art, title and artist, then previous, play/pause and next buttons. Previous and next appear when the app allows them. The card opens Now. The right-click menu shows the available previous and next commands and Open Now.

## State machines and checks

Wisp starts each attempt with a fresh generation and a startup deadline. After the pipe connects, Wisp sends initialize and waits for initialized and the first view before accepting clicks. In the ready state it accepts newer views and at most one action request at a time. A matching response resolves the request once. Deadline expiry, disable and pipe failure close the attempt and resolve any pending request as timed out or canceled. A worker cancels pending pipe I/O, waits for Windows to release its I/O buffers, closes the job and joins the pipe reader before restarting. The dock discards stale generations and stops accepting updates when a worker is disabled.

The companion waits for initialize, verifies the ID and version, and replies only after it can provide a view. It accepts increasing request IDs, checks every action against the revision and view it published, and gives each accepted request one reply or terminal outcome. It closes when the pipe disconnects or a deadline fails. Both endpoint state machines live in the shared crate. The Windows transport assigns generations and supplies monotonic times to the host state machine.

Kani proves the critical parts for every input: all four-byte header values, text validation for all two-byte values, round trips of the fixed-size routes across all valid numeric fields, and the lifecycle rules for generations, revisions, request dispositions and the companion's duplicate and deadline checks. Each proof finishes in seconds. Frames that carry text, such as initialize and dock views, are checked by tests instead: proptest exercises all routes and bounded view sizes, including Unicode labels. The maximum-view test encodes the exact largest legal frame. The Linux workflow also runs a cargo-fuzz target that requires every accepted frame to encode to the original bytes. The allocation bound follows from the fixed buffer and inline types, with no allocator in the crate.

Stateright explores two generations, one action per generation and two queued messages in each direction. It uses the production endpoint state machines with modeled OS resources. The model checks stale delivery, disable and teardown, response, timeout and cancel dispositions, and queue capacity. It also checks that a healthy boot reaches ready when protocol events run before the deadline, and that startup and action hangs reach cleanup when deadlines fire.

Windows tests cover the actual pipe, job and cancellation behavior using an isolated fixture. The soak repeats 240 crash, restart and disable cycles and tests a companion that stays alive without answering. It counts child processes, threads, handles and private bytes after each batch. Transport-owned handles must reach zero. The total process handle count allows two handles of variation from the Windows runtime, and the private byte check allows up to 2 MiB of allocator retention. A separate media test checks play and pause with a muted fixture session.

## Cost on the test machine

A media view with two buttons, a title and three menu items takes 124 bytes including the length prefix. The same fields use 375 bytes in the compact JSON-RPC draft. Over 200,000 release-mode iterations, the binary view took about 117 ns to encode and 281 ns to decode, excluding I/O. The Wisp release executable went from 3,658,240 to 3,790,336 bytes with the host and dock integration.

In a three-second idle sample of the isolated Windows test harness, the host with plugins off, the host with media enabled, and the media process each recorded zero CPU ticks. The media process used about 2 MiB of private memory. In the isolated soak, the host ended with zero children and zero transport-owned handles. Total handles were 187 before and 188 after, threads held at five, and private bytes went from 2,031,616 to 2,023,424.

## Presenters

Wisp reads presenter manifests when it loads its config, and never starts a process for them. A missing, malformed or incompatible manifest keeps the built-in layout.

**Tray list.** The hidden-icon flyout becomes a list. Each row shows the icon and a label: the indexed app that owns the icon, then the icon's tooltip, then "Application". Known shared owners, such as Explorer, prefer the tooltip. Order, clicks and menus are the same as in the grid.

**Labelled icons.** Each window gets its own dock button with the app icon and the window title, as on the Windows 11 taskbar. A blank title shows the app name. Windows of one app stay together in the order they opened. A pin with no windows shows only its icon. `max-width` sets the widest button in DIPs (default 160, from 50 to 176). The row shrinks buttons before it scrolls. Side docks use the full dock width. A click activates or minimizes that window. Menus, Jump Lists, pin drag and Win+number still work by app.

## Plugin store

Settings › Plugins lists the plugins in the public index at
`https://raw.githubusercontent.com/SumirSeth/wisp-plugins/main/index.toml`
and installs them without a sign-in.

When Browse loads, Wisp compares each installed package with its compatible
listing. A missing or extra file, or a SHA-256 hash that differs from the
index, makes an update available. Use **Update** for one plugin or **Update all**
to update them in order. Updates keep each plugin's enabled state and settings.

The index:

```toml
schema = 1

[[plugin]]
id = "media@wisp"
name = "Media"
description = "What's playing, with art and controls, in the dock."
author = "Wisp"
version = "0.1.0"
api = "0.1"
homepage = "https://github.com/SumirSeth/wisp-plugins/tree/main/plugins/media"

[[plugin.file]]
name = "plugin.toml"
url = "https://github.com/SumirSeth/wisp-plugins/releases/download/media-v0.1.0/plugin.toml"
sha256 = "<64 hex digits>"

[[plugin.file]]
name = "wisp-media.exe"
url = "https://github.com/SumirSeth/wisp-plugins/releases/download/media-v0.1.0/wisp-media.exe"
sha256 = "<64 hex digits>"
```

Rules Wisp enforces when it reads the index:

- The index is at most 1 MiB and lists at most 500 plugins. A listing that
  breaks a rule is skipped; the rest still show.
- `id` follows the plugin ID rules. `name` is at most 40 bytes, `description`
  at most 120, `author` at most 40, all single-line.
- Each listing has 1 to 16 files. `name` is a plain file name, never a path,
  and one of them is `plugin.toml`. `url` is `https://`. `sha256` is the
  file's hash in hex. A file is at most 32 MiB.
- A listing is official only if its ID ends in `@wisp` and every file comes
  from `https://github.com/SumirSeth/wisp-plugins/releases/download/`.
  Every other listing is shown as unofficial.
- A listing whose `api` differs from Wisp's plugin API is shown but cannot be
  installed.

Installing downloads every file, checks its SHA-256, and moves the package
into the plugins folder in one step, so a failed install leaves nothing
behind. Installing does not turn the plugin on.

Third-party plugins are listed by a pull request to SumirSeth/wisp-plugins
that adds an entry to `index.toml`, with files hosted in the author's own
release. The pull request's checks verify the entry and the hashes.
