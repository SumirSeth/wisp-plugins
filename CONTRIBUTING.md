# Listing a plugin in the Wisp store

Wisp's Settings › Plugins page lists every plugin in [`index.toml`](index.toml).
Plugins made by Wisp are official. Anyone can list their own plugin; it shows
with an "Unofficial" tag, and Wisp asks before installing it.

## Before you start

- Build your plugin against the plugin API described in
  [BUILDING.md](BUILDING.md).
- Pick an ID like `name@you`: lowercase letters, digits and hyphens, at most 48
  bytes. IDs ending in `@wisp` are reserved for official plugins.
- Publish your package's files in a release of your own repository. Each file
  needs a stable download URL, and `plugin.toml` must be one of them.

## Add your entry

Open a pull request that adds one `[[plugin]]` table to `index.toml`:

```toml
[[plugin]]
id = "weather@you"
name = "Weather"
description = "Today's forecast in the dock."
author = "Your Name"
version = "1.0.0"
api = "0.1"
homepage = "https://github.com/you/wisp-weather"

# Optional: the icon the store shows.
[plugin.icon]
url = "https://github.com/you/wisp-weather/releases/download/v1.0.0/icon.png"
sha256 = "<SHA-256 of the file>"

# Optional: the picture on its card, exactly 840 by 300 pixels.
[plugin.preview]
url = "https://github.com/you/wisp-weather/releases/download/v1.0.0/preview.png"
sha256 = "<SHA-256 of the file>"

[[plugin.file]]
name = "plugin.toml"
url = "https://github.com/you/wisp-weather/releases/download/v1.0.0/plugin.toml"
sha256 = "<SHA-256 of the file, 64 hex digits>"

[[plugin.file]]
name = "wisp-weather.exe"
url = "https://github.com/you/wisp-weather/releases/download/v1.0.0/wisp-weather.exe"
sha256 = "<SHA-256 of the file>"
```

Get a file's SHA-256 with `Get-FileHash <file>` in PowerShell or `sha256sum <file>`.

Limits: `name` and `author` at most 40 bytes, `description` at most 120, all on
one line; 1 to 16 files of at most 32 MiB each; plain file names with no
folders. The icon is a square PNG, 16 to 256 pixels, of at most 64 KiB. The preview is
a PNG of at most 256 KiB.

The pull request's checks download every file and compare its SHA-256, and
check that `plugin.toml` has the same `id`, `api`, `name` and `description` as
your entry, so Wisp shows the same name in the store and once installed. To check
before you open it:

```sh
python tools/index.py check --download --only weather@you
```

## Updating

Publish a new release, then open a pull request that changes `version`, the
URLs and the hashes. Never replace files in a release that is already listed:
the hashes stop matching and Wisp refuses to install it.

## What Wisp checks

Wisp installs a plugin only if every file matches its SHA-256 in the index.
Installing doesn't run it; it runs once the user turns it on. Wisp does not review what an
unofficial plugin does. Listings that mislead users or harm their computers are
removed.
