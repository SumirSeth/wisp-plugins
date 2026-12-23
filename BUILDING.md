# Building Wisp plugins

A plugin describes what to show, and Wisp draws it. There are two kinds:

- A **process plugin** is a small Windows program that talks to Wisp over a named pipe. It can add dock sections, Now tiles, launcher results, shortcuts and a clock face. Media, Quick Notes, System Monitor and Focus Timer work this way.
- A **presenter** changes how Wisp draws a part it already has. It is a manifest with no program. Tray List and Labelled Icons work this way.

## Quick start

You need Windows and [Rust](https://rustup.rs).

1. Fork this repository and clone your fork.
2. Build the [starter plugin](examples/starter):

   ```powershell
   .\tools\build.ps1 starter
   ```

3. Copy `dist\starter@example` into `%APPDATA%\wisp\plugins`.
4. In Wisp, open **Settings > Plugins** and turn on **Starter**. A click counter appears in the dock.

To make it yours:

1. Choose an ID such as `weather@you`. Change it in `plugin.toml` and in `ID` in `src/main.rs`.
2. Change `dock_view` in `src/main.rs` to describe what your plugin shows.
3. Change `serve` to react to clicks, settings and launcher queries.

Wisp keeps your program running while the plugin is on. To replace the program, turn the plugin off, copy the new file, and turn it on again.

To share your plugin, see [CONTRIBUTING.md](CONTRIBUTING.md). The rest of this page covers the package. [PROTOCOL.md](PROTOCOL.md) covers the messages between Wisp and your program.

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

API 0.x is experimental. Wisp requires an exact match between the manifest version, the version it requests, and the version the companion accepts. A package built for a different version stays hidden. The shared Rust types and frame helpers are in Wisp's [`wisp-plugin-api`](https://github.com/SumirSeth/wisp/tree/feat/plugins/crates/wisp-plugin-api) crate.

## Version, icon and preview

- `version = "1.2.3"` is the plugin's own version: one to three numbers separated by dots. Wisp offers an update only when the store lists a greater version.
- `icon = "icon.png"` names a square PNG in the package, 16 to 256 pixels per side and at most 64 KiB. Without one, Settings shows the first letter of the plugin's name.
- A store listing can also have a preview picture: a PNG of exactly 840 by 300 pixels, at most 256 KiB. It is part of the listing, not the package. See [CONTRIBUTING.md](CONTRIBUTING.md). To see how it looks first, put it in your installed plugin's folder as `preview.png`.

## Plugin settings

Add up to 12 `[[setting]]` tables to the manifest. Wisp draws the controls in **Settings > Plugins**. Select an installed plugin to see them, even when it is off.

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
| `slider` | A signed 64-bit integer with the same bounds, step and unit fields as `number`. Wisp draws a slider. |
| `color` | A string containing `#RRGGBB` or an empty string. |
| `path` | A single-line string up to 256 bytes. Set `folder = true` for a folder picker. |
| `secret` | An empty default. Wisp protects the saved override and supplies the effective value to the companion. |

Unknown fields or invalid settings make the package invalid. Choice values and text exclude control characters and line separators.

Wisp saves changes in `config.toml` under `[plugin-settings."labelled-icons@wisp"]` (one table per plugin ID). It writes values that differ from their defaults. **Reset** removes the declared overrides. Removing a plugin in Settings removes its whole table. Unknown keys and invalid saved values are ignored.

Presenters apply settings on config reload. Labelled Icons declares `max-width`, the widest button, which takes precedence over the older top-level `max-width` field. Tray List declares `max-width`, the widest the list grows; it still fits its contents and the screen below that.

For a process plugin with declarations, Wisp sends the full settings snapshot after `initialized` and again when an effective value changes. The snapshot includes defaults. The companion can use it before sending its first view and can publish a new view in response. Settings messages have no reply. The snapshot is read-only for the companion. Users edit values through Wisp. Companions with no declarations receive the original API 0.1 messages.

## Clock

An executable plugin can declare an empty `[clock]` table in its manifest.
Wisp shows the face of the lowest-ID enabled clock plugin with a published face. Clearing a face or disconnecting lets the next plugin show its face. The built-in time and date appear when no plugin supplies a face. The calendar card remains available on hover.

Publish a `ClockView` with a rising revision after initialization. The displayed plugin receives only clicks and signed wheel notches through `ClockActivate`. Reply with `ClockActivated` within the two-second request deadline.

## Presenters

Wisp reads presenter manifests when it loads its config, and never starts a process for them. A missing, malformed or incompatible manifest keeps the built-in layout.

**Tray list.** The hidden-icon flyout becomes a list. Each row shows the icon and a label: the indexed app that owns the icon, then the icon's tooltip, then "Application". Known shared owners, such as Explorer, prefer the tooltip. Order, clicks and menus are the same as in the grid.

**Labelled icons.** Each window gets its own dock button with the app icon and the window title, as on the Windows 11 taskbar. A blank title shows the app name. Windows of one app stay together in the order they opened. A pin with no windows shows only its icon. `max-width` sets the widest button in DIPs (default 160, from 50 to 176). The row shrinks buttons before it scrolls. Side docks use the full dock width. A click activates or minimizes that window. Menus, Jump Lists, pin drag and Win+number still work by app.
