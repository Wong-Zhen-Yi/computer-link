# Run on the Windows host. Only the upstream installer requests elevation.
[CmdletBinding()]
param([switch]$Unattended)

$ErrorActionPreference = 'Stop'
$version = '0.9.8.1'
$arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
switch ($arch) {
    'AMD64' {
        $platform = 'x64'
        $hash = '38cad6d4432b52d5bb9409d9ad03b72fdffc4ada4cd3a48fbeca1a2752a8518a'
    }
    'ARM64' {
        $platform = 'arm64'
        $hash = 'cab7ff97f79275eeb5c5b8bb2eb3111ff6b6c4eead07d9bec9be5bd1e3a35800'
    }
    default { throw "Unsupported Windows architecture $arch" }
}
if (Test-Path "$env:ProgramFiles\USBip\usbip.exe") {
    Write-Host 'USBip is already installed. Use Share mic in Computer Link.'
    return
}

Write-Warning 'USBip setup briefly restarts USB hubs. Finish USB transfers and calls first. The publisher recommends creating a restore point.'
$package = "USBip-$version-$platform.exe"
$download = "https://github.com/vadimgrn/usbip-win2/releases/download/v.$version/$package"
$work = New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString()))
try {
    $file = Join-Path $work.FullName $package
    Invoke-WebRequest -Uri $download -OutFile $file -UseBasicParsing
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash -ne $hash) {
        throw 'Unexpected installer checksum. Installation cancelled.'
    }
    $options = @('/COMPONENTS=main,client', '/NORESTART')
    if ($Unattended) { $options += @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/SP-') }
    $setup = Start-Process -FilePath $file -ArgumentList $options -Wait -PassThru
    if ($setup.ExitCode -eq 3010) {
        Write-Host 'Restart Windows before sharing your microphone.'
    } elseif ($setup.ExitCode -ne 0) {
        throw "USBip setup exited with code $($setup.ExitCode)"
    } else {
        Write-Host 'Start sharing, then choose Computer Link Microphone in the recording app.'
    }
} finally {
    Remove-Item -LiteralPath $work.FullName -Recurse -Force
}
