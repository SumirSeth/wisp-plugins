# Builds plugins/<Plugin> into dist/<id> and prints the package folder.
param([Parameter(Mandatory = $true)][string]$Plugin)

$ErrorActionPreference = 'Stop'
$source = Join-Path $PSScriptRoot "../plugins/$Plugin"
if (Test-Path -LiteralPath (Join-Path $source 'build.ps1')) {
    & (Join-Path $source 'build.ps1') | Select-Object -Last 1
} else {
    $id = (Select-String -LiteralPath (Join-Path $source 'plugin.toml') -Pattern '^id = "(.+)"$').Matches[0].Groups[1].Value
    $package = Join-Path $PSScriptRoot "../dist/$id"
    [IO.Directory]::CreateDirectory($package) | Out-Null
    Copy-Item -LiteralPath (Join-Path $source 'plugin.toml') -Destination $package -Force
    if (Test-Path -LiteralPath (Join-Path $source 'icon.png')) {
        Copy-Item -LiteralPath (Join-Path $source 'icon.png') -Destination $package -Force
    }
    (Resolve-Path -LiteralPath $package).Path
}
