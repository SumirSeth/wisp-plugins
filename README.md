# Wisp plugins

Plugins for [Wisp](https://github.com/SumirSeth/wisp). Install them from
Settings › Plugins in Wisp, or browse them
[online](https://sumirseth.github.io/wisp/plugins.html).

- [Media](plugins/media/README.md): see what's playing and control it.
- [Quick Notes](plugins/quick-notes/README.md): jot something down from the launcher.
- [System Monitor](plugins/system-monitor/README.md): CPU and memory, live in the dock.
- [Focus Timer](plugins/focus-timer/README.md): scroll on the clock to start a countdown.
- [Tray List](plugins/tray-list/README.md): hidden tray icons, with their names.
- [Labelled Icons](plugins/labelled-icons/README.md): window titles beside dock icons.

[`index.toml`](index.toml) is the list the Wisp store reads. It includes
plugins made by others, which Wisp shows as unofficial. To list yours, see
[CONTRIBUTING.md](CONTRIBUTING.md).

To build your own, start with the [quick start](BUILDING.md#quick-start).

## Releasing an official plugin

Push a tag named for the plugin's folder and version, such as `media-v0.1.0`.
The release workflow builds the package, publishes it as a GitHub release, and
adds it to `index.toml`.
