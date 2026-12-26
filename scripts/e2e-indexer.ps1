<#
.SYNOPSIS
    Ujian hujung ke hujung pengindeks Cari dan paipnya pada volum NTFS sementara (VHDX).
    End-to-end test of the Cari indexer and its pipe on a temporary NTFS volume (VHDX).

.DESCRIPTION
    Needs an elevated PowerShell (Windows PowerShell 5.1 or later). Creates a
    512 MB VHDX as scripts\e2e-vhd.ps1 does (shared helpers in
    scripts\lib-e2e.ps1), then starts `cari.exe --indexer` elevated with
    CARI_DATA_DIR set to a fresh temporary folder and CARI_PIPE set to a pipe
    name of its own, so Boss's real indexer and data folder are never touched.

    Checks:
      1. The indexer answers `status`: running, fast mode, the VHD in fast mode.
         A second `--indexer` exits 0 at once.
      2. A file created on the VHD is found within 1 s (time measured).
      3. A rename and a delete are seen within 1 s each; deleting one name of
         a hard link keeps the other.
      4. A client with a basic-user token (a one-off scheduled task for the
         same logged-on user with RunLevel Limited, medium integrity) gets results through the pipe: it connects to the
         elevated indexer and its exe check passes across integrity levels.
      5. Privacy per client: Z:\$Recycle.Bin\S-1-5-21-1-2-3-1001\rahsia.txt
         is hidden from that client, and shown with --semua.
      6. `cari henti` makes the indexer exit (code 0) within 3 s, and the
         index file is saved.
      7. Carry: a file created while no indexer runs, then an elevated
         `cari indeks-semula` (saves the index file, mtime T1); the indexer
         started after it loads that file without rescanning or saving it
         (mtime still T1) and finds the file.
      8. With the indexer killed, `cari cari` still answers (local fallback),
         elevated and for the basic-user client (which reads the elevated
         indexer's saved files).
      9. A release build ignores the test hooks when elevated.

    Every check prints PASS or FAIL; the script exits 0 only when all pass,
    1 when any fails, 2 when it cannot run (not elevated, cari.exe missing,
    VHD setup failed). The indexer is killed, the VHDX detached and deleted
    and the temporary folders removed at the end, whatever happened.

    Only the VHD is indexed: before the indexer starts, the script writes
    settings.toml in its temporary data folder with every other volume root
    (Win32_Volume, Win32_MountPoint and DriveInfo) in excluded_volumes, and
    check 1 asserts that `status` lists the VHD alone.

    Before anything else the script runs `--version` with the test hooks set
    and exits 2 when the build ignores them (an elevated release build does),
    since such a build would use Boss's real data folder and pipe. Every
    basic-user process (cmd.exe running the client batch file, and the
    cari.exe it starts) is killed at the end too.

    Plain ASCII on purpose (see scripts\e2e-vhd.ps1).

.PARAMETER Exe
    cari.exe to test. Default: target\e2e\cari.exe (`cargo build --profile
    e2e`): optimised like release, so the 1 s checks measure real speed, but
    with debug assertions on, so an elevated run honours CARI_PIPE and
    CARI_DATA_DIR. A debug build works too, only slower.

.PARAMETER ReleaseExe
    The release cari.exe for check 9. Skipped when it does not exist.

.EXAMPLE
    cargo build --profile e2e
    .\scripts\e2e-indexer.ps1
#>
param(
    [string]$Exe = (Join-Path $PSScriptRoot '..\target\e2e\cari.exe'),
    [string]$ReleaseExe = (Join-Path $PSScriptRoot '..\target\release\cari.exe')
)

$ErrorActionPreference = 'Stop'

# ---------------------------------------------------------------- admin first
$principal = New-Object Security.Principal.WindowsPrincipal(
    [Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    [Console]::Error.WriteLine('Skrip ini perlu dijalankan sebagai pentadbir (Run as administrator).')
    [Console]::Error.WriteLine('This script must be run as administrator (elevated PowerShell).')
    exit 2
}

if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) {
    [Console]::Error.WriteLine("cari.exe tidak dijumpai / not found: $Exe")
    [Console]::Error.WriteLine('Bina dahulu / build first: cargo build --profile e2e')
    exit 2
}
$Exe = (Resolve-Path -LiteralPath $Exe).Path

# ---------------------------------------------------------------- helpers
. (Join-Path $PSScriptRoot 'lib-e2e.ps1')

# A build that drops the test hooks would use Boss's real pipe and data.
Assert-HooksHonoured $Exe

# Longest wait for the indexer's first load of every volume.
$ReadyTimeoutS = 600
# The spec's targets.
$LiveLimitMs = 1000
$StopLimitMs = 3000

function Invoke-Cari([string[]]$ArgList) {
    return Invoke-Tool $Exe $ArgList -Utf8
}

# Starts `cari --indexer` with this process's environment (CARI_* set by
# the caller), without a window. Returns the Process.
function Start-Indexer {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $Exe
    $psi.Arguments = '--indexer'
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $p = [Diagnostics.Process]::Start($psi)
    $script:Started.Add($p)
    return $p
}

# The indexer's log (elevated: <data>\indexer\cari.log), read while the
# indexer may be writing it.
function Read-IndexerLog {
    if (-not (Test-Path -LiteralPath $script:LogFile)) { return '' }
    $fs = [IO.File]::Open($script:LogFile, 'Open', 'Read', 'ReadWrite, Delete')
    try {
        $reader = New-Object IO.StreamReader($fs, [Text.Encoding]::UTF8)
        return $reader.ReadToEnd()
    } finally {
        $fs.Dispose()
    }
}

# How many times the log says the VHD was loaded ("Z:\: 12 entries, Fast").
function Get-LoadCount {
    $pattern = [regex]::Escape($script:Root) + ': \d+ entries'
    return [regex]::Matches((Read-IndexerLog), $pattern).Count
}

# Waits until the log says the VHD was loaded once more than $Before times
# (the indexer answers its first Hello only after loading every volume, and
# a client gives up after 5 s). $true when it did, $false when the indexer
# exited or time ran out.
function Wait-IndexerReady($Process, [int]$Before) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt $ReadyTimeoutS) {
        if ($Process.HasExited) { return $false }
        if ((Get-LoadCount) -gt $Before) {
            Start-Sleep -Milliseconds 300   # live threads start, then it serves
            return $true
        }
        Start-Sleep -Milliseconds 250
    }
    return $false
}

# Paths on the VHD that `cari cari $Query` returns.
function Find-Paths([string]$Query) {
    $r = Invoke-Cari @('cari', $Query, $script:Root, '--json', '--limit', '0')
    return @(Get-VhdHits $r | ForEach-Object { $_.path })
}

# Runs $Test (true when done) until it is true or $LimitMs * 5 has passed.
# Returns the milliseconds from $Since (a running Stopwatch) to the first
# true, or -1.
function Measure-Until($Since, [int]$LimitMs, [scriptblock]$Test) {
    while ($Since.ElapsedMilliseconds -lt (5 * $LimitMs)) {
        if (& $Test) { return [int]$Since.ElapsedMilliseconds }
        Start-Sleep -Milliseconds 10
    }
    return -1
}

# Runs cari.exe commands as a basic user: a one-off scheduled task for the
# same logged-on account with RunLevel Limited runs with that account's
# token without administrator rights, at medium integrity. (`runas
# /trustlevel:0x20000` no longer lowers the integrity level on Windows 11:
# its process stays High.) The task returns at once, so the commands write
# their output to files and a last marker file. Returns Groups (whoami /groups) and Runs
# (Code, Out, Err per command).
function Invoke-AsBasicUser([object[]]$Commands) {
    $dir = Join-Path $script:WorkDir ('basic-' + [guid]::NewGuid().ToString('N'))
    [void][IO.Directory]::CreateDirectory($dir)
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add('@echo off')
    $lines.Add("set CARI_PIPE=$env:CARI_PIPE")
    $lines.Add("set CARI_DATA_DIR=$env:CARI_DATA_DIR")
    $lines.Add('set CARI_LANG=en')
    $lines.Add('set CARI_ROOTS=')
    $lines.Add("%SystemRoot%\System32\whoami.exe /groups > `"$dir\groups.txt`" 2>&1")
    for ($i = 0; $i -lt $Commands.Count; $i++) {
        $cmd = ((@($Exe) + @($Commands[$i])) | ForEach-Object { ConvertTo-Arg $_ }) -join ' '
        $lines.Add("$cmd > `"$dir\$i.out`" 2> `"$dir\$i.err`"")
        # Redirection first: "echo 1> file" would redirect handle 1.
        $lines.Add("> `"$dir\$i.code`" echo %ERRORLEVEL%")
    }
    $lines.Add("> `"$dir\done.txt`" echo done")
    $bat = Join-Path $dir 'client.cmd'
    [IO.File]::WriteAllLines($bat, $lines, [Text.Encoding]::ASCII)

    $task = 'CariE2EBasic-' + [guid]::NewGuid().ToString('N')
    $launch = "task $task"
    $done = Join-Path $dir 'done.txt'
    try {
        $user = [Security.Principal.WindowsIdentity]::GetCurrent().Name
        $action = New-ScheduledTaskAction -Execute "$env:SystemRoot\System32\cmd.exe" -Argument "/c `"$bat`""
        $principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
            -ExecutionTimeLimit (New-TimeSpan -Minutes 10)
        Register-ScheduledTask -TaskName $task -TaskPath '\' -Action $action -Principal $principal `
            -Settings $settings -ErrorAction Stop | Out-Null
        Start-ScheduledTask -TaskName $task -TaskPath '\' -ErrorAction Stop
        for ($i = 0; $i -lt 1200 -and -not (Test-Path -LiteralPath $done); $i++) { Start-Sleep -Milliseconds 250 }
        $launch += ' started'
    } catch {
        $launch += " failed: $($_.Exception.Message)"
    } finally {
        try { Unregister-ScheduledTask -TaskName $task -TaskPath '\' -Confirm:$false -ErrorAction Stop } catch { }
    }
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    $runs = @()
    for ($i = 0; $i -lt $Commands.Count; $i++) {
        $code = $null
        if (Test-Path -LiteralPath "$dir\$i.code") { $code = [int]([IO.File]::ReadAllText("$dir\$i.code").Trim()) }
        $out = ''; $err = ''
        if (Test-Path -LiteralPath "$dir\$i.out") { $out = [IO.File]::ReadAllText("$dir\$i.out", $utf8) }
        if (Test-Path -LiteralPath "$dir\$i.err") { $err = [IO.File]::ReadAllText("$dir\$i.err", $utf8) }
        $runs += [pscustomobject]@{ Code = $code; Out = $out; Err = $err }
    }
    $groups = ''
    if (Test-Path -LiteralPath "$dir\groups.txt") { $groups = [IO.File]::ReadAllText("$dir\groups.txt") }
    return [pscustomobject]@{
        Ran    = (Test-Path -LiteralPath $done)
        Launch = $launch
        Groups = $groups
        Runs   = $runs
    }
}

# The integrity level whoami /groups reports, by its SID (the label's name
# is translated on a localised Windows).
function Get-Integrity([string]$Groups) {
    if ($Groups -match '\bS-1-16-16384\b') { return 'System' }
    if ($Groups -match '\bS-1-16-12288\b') { return 'High' }
    if ($Groups -match '\bS-1-16-8192\b') { return 'Medium' }
    if ($Groups -match '\bS-1-16-4096\b') { return 'Low' }
    return 'unknown'
}

# Every root a volume may be indexed under (drive letters, folder mount
# points, volume GUID paths), except $Keep. Extra entries are harmless:
# an excluded root that is not a volume's matches nothing.
function Get-OtherVolumeRoots([string]$Keep) {
    $all = New-Object System.Collections.Generic.List[string]
    foreach ($v in @(Get-CimInstance Win32_Volume)) {
        if ($v.Name) { $all.Add([string]$v.Name) }
        if ($v.DriveLetter) { $all.Add("$($v.DriveLetter)\") }
    }
    try {
        foreach ($m in @(Get-CimInstance Win32_MountPoint)) {
            if ($m.Directory -and $m.Directory.Name) { $all.Add([string]$m.Directory.Name) }
        }
    } catch { }
    foreach ($d in [IO.DriveInfo]::GetDrives()) { $all.Add($d.Name) }
    $key = { param($r) $r.Trim().TrimEnd('\').ToLowerInvariant() }
    $keepKey = & $key $Keep
    $seen = @{}
    $out = New-Object System.Collections.Generic.List[string]
    foreach ($r in $all) {
        $k = & $key $r
        if ($k -eq '' -or $k -eq $keepKey -or $seen.ContainsKey($k)) { continue }
        $seen[$k] = $true
        if (-not $r.EndsWith('\')) { $r = $r + '\' }
        $out.Add($r)
    }
    return $out
}

# settings.toml in $Dir with $Roots in excluded_volumes (TOML basic strings).
function Write-ExcludeSettings([string]$Dir, $Roots) {
    $items = @($Roots | ForEach-Object { '"' + $_.Replace('\', '\\').Replace('"', '\"') + '"' })
    $text = "excluded_volumes = [`n    " + ($items -join ",`n    ") + "`n]`n"
    [IO.File]::WriteAllText((Join-Path $Dir 'settings.toml'), $text, (New-Object System.Text.UTF8Encoding($false)))
}

# Kills what a basic-user client run may have left: cmd.exe running one of
# this run's client.cmd files (under $script:WorkDir) and the cari.exe it
# started. CARI_PIPE reaches those processes through their environment, not
# their command line, so the client.cmd path is what marks them.
function Stop-BasicUserProcesses {
    if (-not $script:WorkDir) { return }
    $procs = @(Get-CimInstance Win32_Process -Filter "Name='cmd.exe' OR Name='cari.exe'")
    $shells = @($procs | Where-Object { $_.Name -eq 'cmd.exe' -and $_.CommandLine -and
        $_.CommandLine.IndexOf($script:WorkDir, [StringComparison]::OrdinalIgnoreCase) -ge 0 })
    $shellIds = @($shells | ForEach-Object { $_.ProcessId })
    $clients = @($procs | Where-Object { $_.Name -eq 'cari.exe' -and ($shellIds -contains $_.ParentProcessId) })
    foreach ($p in @($clients) + @($shells)) {
        try { Stop-Process -Id $p.ProcessId -Force -ErrorAction Stop } catch { }
    }
}

function Get-IndexTime {
    if (-not (Test-Path -LiteralPath $script:IndexFile)) { return $null }
    return (Get-Item -LiteralPath $script:IndexFile).LastWriteTimeUtc
}

# ---------------------------------------------------------------- run
$vhdx = Join-Path $env:TEMP 'cari-e2e-indexer.vhdx'
$script:WorkDir = Join-Path $env:TEMP ('cari-e2e-ix-' + [guid]::NewGuid().ToString('N'))
$dataDir = Join-Path $script:WorkDir 'data'
$script:Started = New-Object System.Collections.Generic.List[object]
$savedEnv = @{
    CARI_DATA_DIR = $env:CARI_DATA_DIR
    CARI_ROOTS    = $env:CARI_ROOTS
    CARI_LANG     = $env:CARI_LANG
    CARI_PIPE     = $env:CARI_PIPE
}
$setupFailed = $false

try {
    # Leftover from an interrupted run.
    Dismount-TestVhd $vhdx

    $script:Letter = Get-FreeLetter
    if (-not $script:Letter) { throw 'no free drive letter / tiada huruf pemacu kosong' }
    $script:Root = "$($script:Letter):\"
    Write-Host "VHDX: $vhdx  ->  $($script:Root)"

    $dp = New-TestVhd $vhdx $script:Letter 'CARIIX'
    if ($dp.Code -ne 0 -or -not (Test-Path -LiteralPath $script:Root)) {
        $setupFailed = $true
        throw "diskpart failed (exit $($dp.Code)):`n$($dp.Out)`n$($dp.Err)"
    }
    $serial = (Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='$($script:Letter):'").VolumeSerialNumber
    if (-not $serial) { $setupFailed = $true; throw 'volume serial unknown' }

    [void][IO.Directory]::CreateDirectory($dataDir)
    # Only the VHD is indexed: every other volume is excluded.
    $others = Get-OtherVolumeRoots $script:Root
    Write-ExcludeSettings $dataDir $others
    Write-Host "Volum lain dikecualikan / other volumes excluded: $($others -join ' ')"
    $indexerDir = Join-Path $dataDir 'indexer'
    $script:IndexFile = Join-Path $indexerDir ('index-' + $serial.ToUpper().PadLeft(8, '0') + '.bin')
    $script:LogFile = Join-Path $indexerDir 'cari.log'

    # Environment for cari: fresh data folder, English messages, real
    # volumes, and a pipe of its own.
    $env:CARI_DATA_DIR = $dataDir
    $env:CARI_LANG = 'en'
    Remove-Item Env:\CARI_ROOTS -ErrorAction SilentlyContinue
    $env:CARI_PIPE = 'cari-e2e-ix-' + [guid]::NewGuid().ToString('N')

    # ------------------------------------------------------------ populate
    $VhdRoot = $script:Root
    for ($d = 0; $d -lt 20; $d++) {
        $dir = Join-Path $VhdRoot ('f{0:D2}' -f $d)
        [void][IO.Directory]::CreateDirectory($dir)
        for ($k = 0; $k -lt 10; $k++) { New-TextFile (Join-Path $dir ('file{0:D3}.txt' -f ($d * 10 + $k))) }
    }
    # Another account's Recycle Bin folder: not a real account (real SIDs
    # have large random sub-authorities).
    $bin = Join-Path $VhdRoot '$Recycle.Bin\S-1-5-21-1-2-3-1001'
    [void][IO.Directory]::CreateDirectory($bin)
    $secret = Join-Path $bin 'rahsia.txt'
    New-TextFile $secret
    [void][IO.Directory]::CreateDirectory((Join-Path $VhdRoot 'keras'))
    $hard1 = Join-Path $VhdRoot 'keras\pautan-satu.txt'
    $hard2 = Join-Path $VhdRoot 'keras\pautan-dua.txt'
    New-TextFile $hard1
    $hl = Invoke-Tool "$env:SystemRoot\System32\fsutil.exe" @('hardlink', 'create', $hard2, $hard1)
    if ($hl.Code -ne 0) { $setupFailed = $true; throw "fsutil hardlink failed: $($hl.Out)$($hl.Err)" }

    # ------------------------------------------------------------ 1 start
    Write-Host 'Memulakan pengindeks (VHD sahaja) / starting the indexer (the VHD only)...'
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $ix = Start-Indexer
    $ready = Wait-IndexerReady $ix 0
    $st = $null
    $volLines = @()
    if ($ready) {
        $st = Invoke-Cari @('status')
        # The first line is the indexer's; one line per volume follows.
        $volLines = @($st.Out -split "`r?`n" | Select-Object -Skip 1 | Where-Object { $_.Trim() -ne '' })
    }
    $first = ''
    if ($st) { $first = @($st.Out -split "`r?`n")[0] }
    $onlyVhd = ($volLines.Count -eq 1) -and $volLines[0].StartsWith($VhdRoot, [StringComparison]::OrdinalIgnoreCase)
    $ok = $ready -and ($st.Code -eq 0) -and ($first -eq 'indexer: running (fast)') -and $onlyVhd -and
        ($volLines[0] -match '\bNTFS\b') -and ($volLines[0] -match '\bfast\b')
    Add-Result 'elevated indexer: status says running (fast) and lists only the VHD, in fast mode' $ok `
        "ready $ready after $([int]$sw.Elapsed.TotalSeconds) s; first line '$first'; volumes: $($volLines -join ' | ')"
    if (-not $ready) { throw "the indexer never loaded the VHD; log:`n$(Read-IndexerLog)" }

    $second = Start-Indexer
    $exited = $second.WaitForExit(15000)
    $code = $null
    if ($exited) { $code = $second.ExitCode }
    Add-Result 'second elevated indexer exits 0 at once, first keeps running' `
        ($exited -and ($code -eq 0) -and -not $ix.HasExited) "exited $exited, code $code"

    # ------------------------------------------------------------ 2 create
    $created = Join-Path $VhdRoot 'langsung-e2e.txt'
    $since = [Diagnostics.Stopwatch]::StartNew()
    New-TextFile $created
    $ms = Measure-Until $since $LiveLimitMs { (Find-Paths 'langsung-e2e') -contains $created }
    Add-Result "live create found within $LiveLimitMs ms" (($ms -ge 0) -and ($ms -le $LiveLimitMs)) "$ms ms"

    # ------------------------------------------------------------ 3 rename, delete, hard link
    $renamed = Join-Path $VhdRoot 'dinamai-e2e.txt'
    $since = [Diagnostics.Stopwatch]::StartNew()
    Rename-Item -LiteralPath $created -NewName 'dinamai-e2e.txt'
    $ms = Measure-Until $since $LiveLimitMs {
        ((Find-Paths 'dinamai-e2e') -contains $renamed) -and (@(Find-Paths 'langsung-e2e').Count -eq 0)
    }
    Add-Result "live rename seen within $LiveLimitMs ms" (($ms -ge 0) -and ($ms -le $LiveLimitMs)) "$ms ms"

    $doomed = Join-Path $VhdRoot 'f00\file000.txt'
    $since = [Diagnostics.Stopwatch]::StartNew()
    Remove-Item -LiteralPath $doomed
    $ms = Measure-Until $since $LiveLimitMs { @(Find-Paths 'file000.txt').Count -eq 0 }
    Add-Result "live delete seen within $LiveLimitMs ms" (($ms -ge 0) -and ($ms -le $LiveLimitMs)) "$ms ms"

    # Every save that holds the last change is written after this.
    $lastChange = (Get-Date).ToUniversalTime()
    $since = [Diagnostics.Stopwatch]::StartNew()
    Remove-Item -LiteralPath $hard1
    $ms = Measure-Until $since $LiveLimitMs { @(Find-Paths 'pautan-satu').Count -eq 0 }
    Start-Sleep -Milliseconds 1500
    $kept = Find-Paths 'pautan-dua'
    Add-Result 'hard link: deleting one name keeps the other (link check on a live volume)' `
        (($ms -ge 0) -and ($ms -le $LiveLimitMs) -and ($kept -contains $hard2)) "removed in $ms ms; kept: $($kept -join ', ')"

    # ------------------------------------------------------------ 4, 5 basic-user client
    $basic = Invoke-AsBasicUser @(
        , @('status')
        , @('cari', 'rahsia', $VhdRoot, '--json')
        , @('cari', 'rahsia', $VhdRoot, '--json', '--semua')
        , @('cari', 'dinamai-e2e', $VhdRoot, '--json')
    )
    $il = Get-Integrity $basic.Groups
    $runs = $basic.Runs
    $bFirst = ''
    if ($runs.Count -gt 0) { $bFirst = @($runs[0].Out -split "`r?`n")[0] }
    $bHits = @()
    if ($runs.Count -gt 3) { $bHits = @(Get-VhdHits $runs[3] | ForEach-Object { $_.path }) }
    $ok = $basic.Ran -and ($il -eq 'Medium') -and ($runs[0].Code -eq 0) -and
        ($bFirst -eq 'indexer: running (fast)') -and ($runs[3].Code -eq 0) -and ($bHits -contains $renamed)
    Add-Result 'basic-user client (medium integrity) gets results from the elevated indexer through the pipe' $ok `
        "ran $($basic.Ran), integrity $il, status '$bFirst' (exit $($runs[0].Code)), search exit $($runs[3].Code): $($bHits -join ', '); $($basic.Launch); stderr: $($runs[0].Err.Trim()) $($runs[3].Err.Trim())"

    $hidden = @()
    $shown = @()
    if ($runs.Count -gt 2) {
        $hidden = @(Get-VhdHits $runs[1] | ForEach-Object { $_.path })
        $shown = @(Get-VhdHits $runs[2] | ForEach-Object { $_.path })
    }
    $ok = $basic.Ran -and ($runs[1].Code -eq 1) -and ($hidden.Count -eq 0) -and
        ($runs[2].Code -eq 0) -and ($shown -contains $secret)
    Add-Result "privacy per client: another account's Recycle Bin hidden, shown with --semua" $ok `
        "default exit $($runs[1].Code): $($hidden -join ', '); --semua exit $($runs[2].Code): $($shown -join ', ')"

    # ------------------------------------------------------------ 6 henti
    $since = [Diagnostics.Stopwatch]::StartNew()
    $h = Invoke-Cari @('henti')
    $left = [math]::Max(0, $StopLimitMs - [int]$since.ElapsedMilliseconds)
    $gone = $ix.WaitForExit($left)
    $stopMs = [int]$since.ElapsedMilliseconds
    if (-not $gone) { $gone = $ix.WaitForExit(30000) }
    $ixCode = $null
    if ($gone) { $ixCode = $ix.ExitCode }
    $saved = Get-IndexTime
    $ok = ($h.Code -eq 0) -and ($h.Out.Trim() -eq 'Indexer stopped.') -and $gone -and ($ixCode -eq 0) -and
        ($stopMs -le $StopLimitMs) -and ($null -ne $saved) -and ($saved -ge $lastChange)
    Add-Result "cari henti: indexer exits 0 within $StopLimitMs ms, index file saved" $ok `
        "henti exit $($h.Code) '$($h.Out.Trim())' $($h.Err.Trim()); indexer exited $gone (code $ixCode) after $stopMs ms; index file $saved (last change $lastChange)"

    $st = Invoke-Cari @('status')
    Add-Result 'after henti: status says the indexer is not running' `
        (@($st.Out -split "`r?`n")[0] -eq 'indexer: not running') (@($st.Out -split "`r?`n")[0])

    # ------------------------------------------------------------ 7 carry
    # A change made while no indexer runs, an elevated reindex that saves
    # it, then an indexer that must carry the saved file over: load it as it
    # is, neither rescan nor save it again.
    $carried = Join-Path $VhdRoot 'semula-e2e.txt'
    New-TextFile $carried
    $rx = Invoke-Cari @('indeks-semula')
    $t1 = Get-IndexTime
    Start-Sleep -Milliseconds 1100   # a later save would show a later mtime
    $before = Get-LoadCount
    $ix = Start-Indexer
    $ready = Wait-IndexerReady $ix $before
    $st = $null
    $r = $null
    $hits = @()
    if ($ready) {
        $st = Invoke-Cari @('status')
        $r = Invoke-Cari @('cari', 'semula-e2e', $VhdRoot, '--json')
        $hits = @(Get-VhdHits $r | ForEach-Object { $_.path })
        Start-Sleep -Milliseconds 1500  # room for a save that should not come
    }
    $t2 = Get-IndexTime
    $sFirst = ''
    if ($st) { $sFirst = @($st.Out -split "`r?`n")[0] }
    $ok = ($rx.Code -eq 0) -and ($null -ne $t1) -and $ready -and ($t2 -eq $t1) -and
        ($sFirst -eq 'indexer: running (fast)') -and ($r.Code -eq 0) -and ($hits -contains $carried) -and
        -not ($r.Err -match 'may be stale')
    Add-Result 'carry: index saved by indeks-semula is loaded by the indexer unchanged (mtime T1) and finds the file' $ok `
        "indeks-semula exit $($rx.Code) $($rx.Err.Trim()); T1 $t1; ready $ready; mtime now $t2; status '$sFirst'; search exit $($r.Code): $($hits -join ', ') $(if ($r) { $r.Err.Trim() })"

    # ------------------------------------------------------------ 8 killed: local fallback
    if (-not $ready) {
        $before = Get-LoadCount
        $ix = Start-Indexer
        $ready = Wait-IndexerReady $ix $before
    }
    if ($ready) {
        $ix.Kill()
        [void]$ix.WaitForExit(10000)
    }
    $r = Invoke-Cari @('cari', 'dinamai-e2e', $VhdRoot, '--json')
    $hits = @(Get-VhdHits $r | ForEach-Object { $_.path })
    Add-Result 'indexer killed: elevated cari cari still answers (local fallback)' `
        ($ready -and ($r.Code -eq 0) -and ($hits -contains $renamed)) "restarted $ready; exit $($r.Code): $($hits -join ', ') $($r.Err.Trim())"

    # Not elevated, the volumes are loaded as saved: from the newer of the
    # data folder's and the elevated indexer's index files. The data folder
    # has none of its own, so a stale hit comes from the indexer's file.
    $basic = Invoke-AsBasicUser @(, @('cari', 'dinamai-e2e', $VhdRoot))
    $run = $basic.Runs[0]
    $staleLine = @($run.Err -split "`r?`n" | Where-Object { ($_ -match 'may be stale') -and $_.Contains($VhdRoot) })
    $ok = $basic.Ran -and ($run.Code -eq 0) -and (@($run.Out -split "`r?`n") -contains $renamed) -and
        ($staleLine.Count -ge 1)
    Add-Result "indexer killed: basic-user cari cari answers from the elevated indexer's saved index" $ok `
        "exit $($run.Code): $($run.Out.Trim()) / $($run.Err.Trim())"

    # ------------------------------------------------------------ 9 release ignores hooks
    if (Test-Path -LiteralPath $ReleaseExe -PathType Leaf) {
        $env:CARI_ROOTS = $VhdRoot
        try {
            # --version stops before any work; the hooks are dropped first.
            $r = Invoke-Tool (Resolve-Path -LiteralPath $ReleaseExe).Path @('--version') -Utf8
        } finally {
            Remove-Item Env:\CARI_ROOTS -ErrorAction SilentlyContinue
        }
        $ok = ($r.Code -eq 0) -and ($r.Err -match 'CARI_PIPE ignored \(elevated\)') -and
            ($r.Err -match 'CARI_DATA_DIR ignored \(elevated\)') -and ($r.Err -match 'CARI_ROOTS ignored \(elevated\)')
        Add-Result 'elevated release build ignores CARI_PIPE, CARI_DATA_DIR, CARI_ROOTS' $ok `
            "exit $($r.Code); $($r.Err.Trim() -replace "`r?`n", ' | ')"
    } else {
        Write-Host "[SKIP] release build ignores the test hooks - not built: $ReleaseExe" -ForegroundColor Yellow
    }
}
catch {
    Add-Result 'script error' $false ($_ | Out-String).Trim()
}
finally {
    Stop-BasicUserProcesses
    foreach ($p in $script:Started) {
        try { if (-not $p.HasExited) { $p.Kill(); [void]$p.WaitForExit(10000) } } catch { }
    }
    foreach ($k in $savedEnv.Keys) {
        if ($null -eq $savedEnv[$k]) { Remove-Item "Env:\$k" -ErrorAction SilentlyContinue }
        else { Set-Item "Env:\$k" $savedEnv[$k] }
    }
    Dismount-TestVhd $vhdx
    if (Test-Path -LiteralPath $script:WorkDir) {
        Remove-Item -LiteralPath $script:WorkDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# ---------------------------------------------------------------- summary
$failedCount = Write-Summary
if ($setupFailed) { exit 2 }
if ($failedCount -gt 0 -or $script:Results.Count -eq 0) { exit 1 }
exit 0
