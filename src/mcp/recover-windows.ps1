# The updater holds this file open with delete-on-close for one Cargo run.
# Its compiler wrapper reads a little-endian Unix deadline. Zero resumes now.
$ErrorActionPreference = 'Stop'
$dir = Join-Path ([Environment]::GetFolderPath('ApplicationData')) 'computer-link\data'
$delay = __DELAY__
if (!(Test-Path -LiteralPath $dir)) { exit 0 }
foreach ($gate in Get-ChildItem -LiteralPath $dir -Filter 'update-build-*.gate' -File) {
    if ($gate.LinkType -or $gate.Name -cnotmatch '^update-build-([0-9]+)-[A-Za-z0-9]{20}\.gate$') { continue }
    $owner = $Matches[1]
    try {
        $file = [IO.File]::Open($gate.FullName, 'Open', 'ReadWrite', 'ReadWrite, Delete')
    } catch [IO.FileNotFoundException] { continue }
    try {
        $bytes = New-Object byte[] 8
        if ($file.Length -ne 8 -or $file.Read($bytes, 0, 8) -ne 8) { continue }
        $now = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
        if ($delay -eq 0 -and [BitConverter]::ToInt64($bytes, 0) -le $now) { continue }
        $until = if ($delay) { $now + $delay } else { 0 }
        $file.Position = 0
        $file.Write([BitConverter]::GetBytes([long]$until), 0, 8)
        $file.Flush()
        $action = if ($delay) { 'PAUSED' } else { 'RESUMED' }
        "$action $owner computer-link update compiler launches"
    } finally { $file.Dispose() }
}
