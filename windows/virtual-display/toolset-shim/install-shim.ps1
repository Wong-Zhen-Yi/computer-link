# Installs the WindowsUserModeDriver10.0 MSBuild shim into every VS 2022
# PlatformToolsets folder so ComputerLinkIdd can build without the WDK VSIX.
$ErrorActionPreference = 'Stop'
$src = Join-Path $PSScriptRoot 'WindowsUserModeDriver10.0'
$targets = @(
  'C:\Program Files\Microsoft Visual Studio\2022\Community\MSBuild\Microsoft\VC\v170\Platforms\x64\PlatformToolsets\WindowsUserModeDriver10.0',
  'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\MSBuild\Microsoft\VC\v170\Platforms\x64\PlatformToolsets\WindowsUserModeDriver10.0',
  'C:\Program Files\Microsoft Visual Studio\2022\Community\MSBuild\Microsoft\VC\v170\Platforms\ARM64\PlatformToolsets\WindowsUserModeDriver10.0',
  'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\MSBuild\Microsoft\VC\v170\Platforms\ARM64\PlatformToolsets\WindowsUserModeDriver10.0'
)
foreach ($dest in $targets) {
  $parent = Split-Path $dest -Parent
  if (-not (Test-Path $parent)) { continue }
  New-Item -ItemType Directory -Force -Path $dest | Out-Null
  Copy-Item (Join-Path $src 'Toolset.props') (Join-Path $dest 'Toolset.props') -Force
  Copy-Item (Join-Path $src 'Toolset.targets') (Join-Path $dest 'Toolset.targets') -Force
  Write-Output "installed $dest"
}
Write-Output 'shim install done'
