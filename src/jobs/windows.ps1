# Runs on the computer that holds the job, read by Windows PowerShell 5.1 from
# standard input after the variables $id, $action, $command, $cwd, $out and
# $lines. ASCII only: standard input is in the console's code page. The block
# runs only once its last line has arrived, so a connection that drops while
# sending this runs none of it.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    $utf8 = New-Object Text.UTF8Encoding $false
    $stdout = [Console]::OpenStandardOutput()
    $dir = Join-Path $env:APPDATA "computer-link\data\jobs\$id"

    function Say($text) {
        $bytes = $utf8.GetBytes("$text`n")
        $stdout.Write($bytes, 0, $bytes.Length)
    }
    function Now { [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() }
    function Load($name) { [IO.File]::ReadAllText("$dir\$name") }
    function Save($name, $text) { [IO.File]::WriteAllText("$dir\$name", $text, $utf8) }
    function Has($name) { Test-Path -LiteralPath "$dir\$name" }
    # Makes a path absolute, starting at $from.
    function Absolute($path, $from) {
        $path = $path.Replace('/', '\')
        if ($path -eq '~') { return $env:USERPROFILE }
        if ($path.StartsWith('~\')) { $path = Join-Path $env:USERPROFILE $path.Substring(2) }
        [IO.Path]::GetFullPath([IO.Path]::Combine($from, $path))
    }
    # The runner, if it is still the process that was started and not another
    # one given the same number since.
    function Runner {
        if (-not (Has 'pid')) { return $null }
        $number, $began = (Load 'pid').Split(' ')
        $process = Get-Process -Id $number -ErrorAction SilentlyContinue
        if ($process -and "$($process.StartTime.ToFileTimeUtc())" -eq $began) { return $process }
        $null
    }
    function Report {
        if (Runner) { $state = 'running' }
        elseif (Has 'stop') { $state = 'stopped' }
        elseif (Has 'exit') { $state = 'finished' }
        else { $state = 'lost' }
        Say "state=$state"
        Say "dir=$dir"
        Say "out=$(Load 'out-path')"
        Say "started=$(Load 'started')"
        if ($state -ne 'running' -and (Has 'exit')) {
            $code, $ended = (Load 'exit').Split(' ')
            Say "exit_code=$code"
            Say "ended=$ended"
        }
        if (Has 'output.log') { Say "log_bytes=$((Get-Item -LiteralPath "$dir\output.log").Length)" }
    }
    function Encoded($text) {
        # As a parameter it can't end the string early, whatever it holds.
        $bytes = [Convert]::ToBase64String($utf8.GetBytes($text))
        "[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('$bytes'))"
    }

    function StartJob {
        $cwd = Absolute $(if ($cwd) { $cwd } else { '~' }) $env:USERPROFILE
        if (-not (Test-Path -LiteralPath $cwd -PathType Container)) { throw "there is no folder $cwd" }
        [void][IO.Directory]::CreateDirectory($dir)
        $out = if ($out) { Absolute $out $cwd } else { "$dir\out" }
        [void][IO.Directory]::CreateDirectory($out)
        Save 'out-path' $out
        Save 'started' (Now)
        # The last three lines turn how the command ended into an exit code,
        # which PowerShell otherwise loses for a program it ran.
        Save 'command.ps1' (@'
try { [Console]::OutputEncoding = New-Object Text.UTF8Encoding $false } catch {}
$ProgressPreference = 'SilentlyContinue'

'@ + $command + @'

if ($?) { exit 0 }
if ($LASTEXITCODE) { exit $LASTEXITCODE }
exit 1
'@)
        # cmd joins both outputs into one file. PowerShell's own redirection
        # would turn errors into objects and the file into UTF-16.
        Save 'run.cmd' '@powershell.exe -NoProfile -NonInteractive -OutputFormat Text -Command "& ([scriptblock]::Create([IO.File]::ReadAllText($env:CL_JOB_DIR + ''\command.ps1'')))" <nul >"%CL_JOB_DIR%\output.log" 2>&1'
        $runner = "`$d = $(Encoded $dir)`n`$env:CL_JOB_OUT = $(Encoded $out)`n`$cwd = $(Encoded $cwd)`n" + @'
$env:CL_JOB_DIR = $d
$env:CL_JOB_ID = Split-Path -Leaf $d
Set-Location -LiteralPath $cwd
& "$d\run.cmd"
$code = $LASTEXITCODE
[IO.File]::WriteAllText("$d\exit.tmp", "$code $([DateTimeOffset]::UtcNow.ToUnixTimeSeconds())")
Move-Item -LiteralPath "$d\exit.tmp" -Destination "$d\exit"
'@
        $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($runner))
        # OpenSSH for Windows ends everything started in a connection when it
        # closes, Start-Process included. A process that Windows' management
        # service starts for this account isn't part of the connection.
        $hidden = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ ShowWindow = [uint16]0 }
        $made = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
            CommandLine = "powershell.exe -NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand $encoded"
            ProcessStartupInformation = $hidden
        }
        if ($made.ReturnValue -ne 0) { throw "Windows could not start the job (error $($made.ReturnValue))" }
        $process = Get-Process -Id $made.ProcessId
        Save 'pid' "$($process.Id) $($process.StartTime.ToFileTimeUtc())"
        Report
    }

    function StopJob {
        $process = Runner
        if ($process) {
            Save 'stop' ''
            # Its error stream would count as a failure.
            $ErrorActionPreference = 'Continue'
            & taskkill.exe /T /F /PID $process.Id 2>&1 | Out-Null
            $ErrorActionPreference = 'Stop'
            [void]$process.WaitForExit(10000)
            if (-not (Has 'exit')) { Save 'exit' "1 $(Now)" }
        }
        Report
    }

    function Logs {
        if (-not (Has 'output.log')) { return }
        # The job still has it open for writing.
        $file = [IO.File]::Open("$dir\output.log", 'Open', 'Read', 'ReadWrite, Delete')
        try {
            if ($lines) {
                # Back from the end, over as many line ends, not counting the
                # one that ends the file. Looks at 4 MiB at most.
                $length = [int][Math]::Min($file.Length, 4MB)
                $buffer = New-Object byte[] $length
                [void]$file.Seek(-$length, 'End')
                $length = $file.Read($buffer, 0, $length)
                $at = $length - 1
                if ($at -ge 0 -and $buffer[$at] -eq 10) { $at-- }
                $left = [int]$lines
                while ($at -ge 0) {
                    $at = [Array]::LastIndexOf($buffer, [byte]10, $at)
                    $left--
                    if ($at -lt 0 -or $left -le 0) { break }
                    $at--
                }
                $stdout.Write($buffer, $at + 1, $length - $at - 1)
            }
            else { $file.CopyTo($stdout) }
        }
        finally { $file.Dispose() }
    }

    try {
        if ($action -ne 'start' -and -not (Has 'started')) { throw "there is no job $id on this computer" }
        switch ($action) {
            'start' { StartJob }
            'status' { Report }
            'stop' { StopJob }
            'logs' { Logs }
        }
        $stdout.Flush()
    }
    catch {
        [Console]::Error.WriteLine($_.Exception.Message)
        exit 3
    }
}
