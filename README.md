<h1 align="center">Wisp plugins</h1>

<p align="center">
  Plugins for <a href="https://github.com/SumirSeth/wisp">Wisp</a>, the dock and launcher for Windows.
</p>

<p align="center">
  <a href="https://sumirseth.github.io/wisp/plugins.html"><img src="https://img.shields.io/badge/browse-online-0891b2?style=flat-square" alt="Browse online"></a>
  <a href="BUILDING.md"><img src="https://img.shields.io/badge/write-a%20plugin-0891b2?style=flat-square" alt="Write a plugin"></a>
  <a href="https://github.com/SumirSeth/wisp-plugins/actions/workflows/check.yml"><img src="https://img.shields.io/github/actions/workflow/status/SumirSeth/wisp-plugins/check.yml?branch=main&style=flat-square" alt="Checks"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/SumirSeth/wisp-plugins?style=flat-square" alt="MIT license"></a>
</p>

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="plugins/media"><img src="plugins/media/preview.png" alt="Media in the Wisp dock"></a><br>
      <b><a href="plugins/media">Media</a></b><br>
      See what's playing and control it.
    </td>
    <td width="50%" valign="top">
      <a href="plugins/quick-notes"><img src="plugins/quick-notes/preview.png" alt="Quick Notes in the Wisp dock"></a><br>
      <b><a href="plugins/quick-notes">Quick Notes</a></b><br>
      Jot something down from the launcher.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <a href="plugins/system-monitor"><img src="plugins/system-monitor/preview.png" alt="System Monitor in the Wisp dock"></a><br>
      <b><a href="plugins/system-monitor">System Monitor</a></b><br>
      CPU and memory, live in the dock.
    </td>
    <td width="50%" valign="top">
      <a href="plugins/focus-timer"><img src="plugins/focus-timer/preview.png" alt="Focus Timer in the Wisp dock"></a><br>
      <b><a href="plugins/focus-timer">Focus Timer</a></b><br>
      Scroll on the clock to start a countdown.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <a href="plugins/tray-list"><img src="plugins/tray-list/preview.png" alt="Tray List in the Wisp dock"></a><br>
      <b><a href="plugins/tray-list">Tray List</a></b><br>
      Hidden tray icons, with their names.
    </td>
    <td width="50%" valign="top">
      <a href="plugins/labelled-icons"><img src="plugins/labelled-icons/preview.png" alt="Labelled Icons in the Wisp dock"></a><br>
      <b><a href="plugins/labelled-icons">Labelled Icons</a></b><br>
      Window titles beside dock icons.
    </td>
  </tr>
</table>

## Install

Open **Settings → Plugins** in Wisp and select **Add**. Plugins arrive with Wisp 1.0.

Each plugin is off until you add it. A plugin's program runs outside Wisp, so one that crashes doesn't take the dock with it.

## Write your own

The [quick start](BUILDING.md#quick-start) takes you from a working example to your own plugin in the dock.

| | |
| --- | --- |
| [BUILDING.md](BUILDING.md) | Write, build and install a plugin |
| [PROTOCOL.md](PROTOCOL.md) | The messages between Wisp and a plugin |
| [CONTRIBUTING.md](CONTRIBUTING.md) | List your plugin in Wisp, or change one of these |
| [`index.toml`](index.toml) | The list Wisp reads |

Plugins by other people show as unofficial in Wisp. Wisp checks that their files match the list, not what they do.

## License

[MIT](LICENSE). A listed plugin keeps its author's license.
