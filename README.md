# Wisp plugins

Plugins for [Wisp](https://github.com/SumirSeth/wisp). Install them from
Settings › Plugins in Wisp, or browse them
[online](https://sumirseth.github.io/wisp/plugins.html).

- [Media](plugins/media/README.md) shows what's playing in the dock, with album art and controls.
- [Tray List](plugins/tray-list/README.md) shows hidden tray icons as a list with their names.
- [Labelled Icons](plugins/labelled-icons/README.md) gives each window its own dock button with its title.

[`index.toml`](index.toml) is the list the Wisp store reads. It includes
plugins made by others, which Wisp shows as unofficial. To list yours, see
[CONTRIBUTING.md](CONTRIBUTING.md).

To build a plugin, see [BUILDING.md](BUILDING.md).

## Releasing an official plugin

Push a tag named for the plugin's folder and version, such as `media-v0.1.0`.
The release workflow builds the package, publishes it as a GitHub release, and
adds it to `index.toml`.
