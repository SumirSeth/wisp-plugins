# Builds a plugin into dist/<id> and prints the package folder.
#
#   ./tools/build.ps1 media
#   ./tools/build.ps1 starter
#
# The name is a folder in plugins/ or examples/. A plugin with a program names
# its Cargo package after the executable in plugin.toml.
param([Parameter(Mandatory = $true)][string]$Plugin)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$source = 'plugins', 'examples' | ForEach-Object { Join-Path $repo "$_/$Plugin" } |
    Where-Object { Test-Path -LiteralPath (Join-Path $_ 'plugin.toml') } | Select-Object -First 1
if (!$source) { throw "No plugin named $Plugin in plugins or examples." }

function Get-ManifestValue([string]$Key) {
    $match = Select-String -LiteralPath (Join-Path $source 'plugin.toml') -Pattern "^$Key = `"(.+)`"" |
        Select-Object -First 1
    if ($match) { $match.Matches[0].Groups[1].Value }
}

$id = Get-ManifestValue 'id'
if ($id -notmatch '^[a-z][a-z0-9-]*@[a-z][a-z0-9-]*$') { throw "$Plugin has no valid id in plugin.toml." }
$files = @(Join-Path $source 'plugin.toml')
$icon = Get-ManifestValue 'icon'
if ($icon) { $files += Join-Path $source $icon }

$executable = Get-ManifestValue 'executable'
if ($executable) {
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo 'target' }
    # Windows PowerShell 5.1 turns cargo's progress into errors. Check its exit code instead.
    $ErrorActionPreference = 'Continue'
    cargo build --locked --release --manifest-path (Join-Path $repo 'Cargo.toml') --target-dir $target `
        -p ([IO.Path]::GetFileNameWithoutExtension($executable)) | Out-Host
    $ErrorActionPreference = 'Stop'
    if ($LASTEXITCODE -ne 0) { throw "Cargo failed with exit code $LASTEXITCODE." }
    $files += Join-Path $target "release/$executable"
}

$package = Join-Path $repo "dist/$id"
[IO.Directory]::CreateDirectory($package) | Out-Null
$files | ForEach-Object { Copy-Item -LiteralPath $_ -Destination $package -Force }
$package
