# Building Wisp plugins

Wisp can load optional plugins from its data folder. A plugin describes what to show and Wisp draws it. Official plugins ship as separate packages:

- `media@wisp` shows media controls in the dock.
- `focus-timer@wisp` shows a countdown in the dock.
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

Drag each plugin section like a built-in section, or add its key to `dock_order`, for example `"plugin:media@wisp/main"`. New sections appear at the end. Hidden sections keep their saved positions and take no space.

## Package format

A package contributes one extension. An executable plugin can declare up to eight dock sections.

```toml
id = "media@wisp"
name = "Media"
description = "Media controls for the dock"
api = "0.1"
extension = "dock-section"
executable = "wisp-media.exe"

[[section]]
id = "main"
name = "Media"
```

Each section has a unique ID of up to 24 lowercase ASCII letters, digits and hyphens. Start with a letter and end with a letter or digit. The display name is single-line text of up to 40 UTF-8 bytes. Without a declaration, the plugin has one section with ID `main`. The wire uses zero-based indices in manifest order. Use `Plugin::view` and `Plugin::attention` for the first section, or `section_view` and `section_attention` for any section.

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

The wire format is still in development. Keep `api = "0.1"` and build against the Wisp commit the companion targets. The Rust types and frame helpers live in `crates/wisp-plugin-api`.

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
| `slider` | An integer between the required `min` and `max`, shown as a slider. Optional `step` defaults to 1. Optional `unit` is single-line text up to 16 bytes. |
| `color` | `#RRGGBB`, or empty for no colour. Wisp shows a hex field. |
| `path` | A file path, or a folder path when `folder = true`. Wisp adds a **Browse** button that opens the Windows picker. Empty is allowed. |
| `secret` | A masked string. Wisp stores it encrypted with Windows DPAPI for the current user; `config.toml` only holds `dpapi:<hex>`. Keep the default empty. |

Unknown fields or invalid settings make the package invalid. Choice values and text exclude control characters and line separators.

## Plugin shortcuts

Add up to 12 `[[shortcut]]` tables to the manifest. Each has a unique `id` (same rules as a setting key), a `name` (up to 40 bytes), and an optional `default`, such as `"Win+Alt+T"`.

```toml
[[shortcut]]
id = "start-stop"
name = "Start or stop"
default = "Win+Alt+T"
```

Wisp registers a shortcut only while its plugin is on. Turning the plugin off unregisters it. A key already used by Wisp or by an earlier plugin is shown in Settings and not registered. Saved keys live in `config.toml` under `[plugin-shortcuts."focus-timer@wisp"]`, keyed by shortcut ID. Settings shows a **Record** button beside each one.

A press sends `Shortcut { id, shortcut }` to the companion, where `shortcut` is the zero-based index in manifest order. Reply with `Plugin::shortcut_reply` (`ShortcutDone { id }`) before the two-second deadline.

Wisp saves changes in `config.toml` under `[plugin-settings."labelled-icons@wisp"]` (one table per plugin ID). It writes values that differ from their defaults. **Reset** removes the declared overrides. Removing a plugin in Settings removes its whole table. Unknown keys and invalid saved values are ignored.

Presenters apply settings on config reload. Labelled Icons declares `max-width`, the widest button, which takes precedence over the older top-level `max-width` field. Tray List declares `max-width`, the widest the list grows; it still fits its contents and the screen below that.

For a process plugin with declarations, Wisp sends the full settings snapshot after `initialized` and again when an effective value changes. The snapshot includes defaults. The companion can use it before sending its first view and can publish a new view in response. Settings messages have no reply.

## Lifecycle and limits

Wisp looks for enabled packages by ID on a worker. With no plugins enabled, the dock host does no plugin directory I/O and creates no plugin process, pipe, thread or timer. When the dock is disabled, its plugin host stops.

The host creates a byte-mode named pipe and starts the executable in its package folder with `--pipe <name>`. The pipe accepts a local connection from the current user and verifies the connected process ID. The child starts inside a job that permits one process, limits its committed memory to 128 MiB, and kills it when Wisp closes the job. A plugin runs with the user's privileges. Install packages from publishers you trust.

Wisp allows five seconds for startup, handshake and the first view, and two seconds for each action response. A deadline, broken connection, or invalid message clears the view and ends the process. Wisp retries with a delay that doubles from one second up to one minute and resets after a session lasting one minute. A missing or invalid package can be retried on config reload or restart. An idle connection has no heartbeat or polling timer. If a companion hangs while idle, the next request exposes the hang and starts its deadline.

Each section keeps its latest pending view and attention state. A connection accepts bursts of 16 view or attention updates and refills the allowance at 32 per second. One action can be outstanding per plugin. Clicks use the reported revision. For wheel and menu requests, keep the action ID stable as long as it means the same thing.

## Wire format

Use `wisp_plugin_api::{encode, decode, payload_len}` with caller-owned buffers. A frame starts with a four-byte little-endian payload length between 2 and 20,635 bytes. The payload starts with version byte 1 and a route byte.

| Tag and route | Direction | Purpose |
| --- | --- | --- |
| 1 `Initialize` | Host ? plugin | Identifies the plugin and opens the handshake. |
| 2 `Initialized` | Plugin ? host | Confirms the handshake. |
| 3 `DockView` | Plugin ? host | Replaces or hides a section at a newer revision. |
| 4 `Activate` | Host ? plugin | Invokes an action for a section and view revision. |
| 5 `Activated` | Plugin ? host | Replies to an activation or scroll with the same section and request ID. |
| 6 `Settings` | Host ? plugin | Sends all declared settings, including defaults. |
| 7 `Scroll` | Host ? plugin | Sends a signed wheel delta in notches for a section action. |
| 8 `Attention` | Plugin ? host | Reveals and highlights a section, or clears its highlight. |
| 9 `Environment` | Host ? plugin | Sends light/dark, RGB accent, edge, effective DPI, UI language and reduced motion. |
| 10 `RegisterIcon` | Plugin ? host | Registers a bitmap under a u16 ID for this connection. |
| 11 `Shortcut` | Host ? plugin | A plugin shortcut was pressed, by manifest index. |
| 12 `ShortcutDone` | Plugin ? host | Replies to `Shortcut` with the same request ID. |

Wisp sends the environment after the handshake and whenever a field changes. DPI 96 is 100% scale. Environment, settings and icon registration have no reply. A section revision starts at 1 and increases independently of other sections.

## Views and icons

A view has its own tooltip, optional card, one to six buttons, and up to 16 menu rows. A card can show a title, a second line, and opaque RGB artwork up to 64 ? 64 pixels. It can also use an icon when artwork is absent. Menu rows can have an icon, a check mark or a disabled state, or can be a separator. Wisp draws all of it.

Register icons after acknowledging the handshake and before publishing views that reference them. Register each ID once per connection, up to 32 icons. Both formats are square and at most 48 ? 48 pixels. Masks use one alpha byte per pixel. Colour icons use four premultiplied RGBA bytes per pixel. Use `Icon::Custom(id)` for the theme's icon colour or `Icon::CustomAccent(id)` for its accent. The host scales the bitmap and applies tint to masks. It clears the cache when the connection ends. Built-in glyphs and short labels are also available.

Media uses the first section for its playback card and buttons. Focus Timer registers its timer mask once and uses a short countdown label while running.

## Checks

Wisp's plugin protocol workflow runs the model, property tests, Kani proofs, fuzz target, and isolated Windows supervisor soak. Run these commands from the plugins checkout.

```powershell
cargo build --workspace --release --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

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
