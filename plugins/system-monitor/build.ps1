param([string]$Destination = (Join-Path $PSScriptRoot '../../dist'))

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$manifest = Join-Path $repo 'Cargo.toml'
$target = if ($env:CARGO_TARGET_DIR) {
    $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($env:CARGO_TARGET_DIR)
} else {
    Join-Path $repo 'target'
}
$destinationRoot = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
# Windows PowerShell 5.1 turns a native command's stderr into an error record,
# and cargo writes its progress there. Let it through and check the exit code.
$ErrorActionPreference = 'Continue'
cargo build --locked --release --manifest-path $manifest --target-dir $target -p wisp-system-monitor
$ErrorActionPreference = 'Stop'
if ($LASTEXITCODE -ne 0) { throw "Cargo failed with exit code $LASTEXITCODE." }

$package = Join-Path $destinationRoot 'system-monitor@wisp'
[IO.Directory]::CreateDirectory($package) | Out-Null
Copy-Item -LiteralPath (Join-Path $target 'release/wisp-system-monitor.exe') -Destination $package -Force
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'plugin.toml') -Destination $package -Force
if (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'icon.png')) {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'icon.png') -Destination $package -Force
}
Write-Output $package
