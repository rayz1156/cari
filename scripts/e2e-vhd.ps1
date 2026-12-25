<#
.SYNOPSIS
    Ujian hujung ke hujung Cari pada volum NTFS sementara (VHDX).
    End-to-end test of Cari on a temporary NTFS volume (VHDX).

.DESCRIPTION
    Needs an elevated PowerShell (Windows PowerShell 5.1 or later). Creates a
    512 MB dynamic VHDX in %TEMP%, formats it NTFS, gives it the first free
    drive letter, fills it with test files and runs cari.exe against it with
    CARI_DATA_DIR pointing at a fresh temporary folder. Every check prints
    PASS or FAIL; the script exits 0 only when all pass, 1 when any fails,
    2 when it cannot run (not elevated, cari.exe missing, VHD setup failed).
    The VHDX and the temporary data folder are always removed at the end.

    Cari indexes every mounted volume, not only the VHD, and has no switch to
    limit it, so the first run rescans all of them. Assertions only look at
    paths on the VHD's drive letter.

    This file is plain ASCII on purpose: non-ASCII test names are built from
    code points, so Windows PowerShell 5.1 reads the script correctly with or
    without a BOM.

.PARAMETER Exe
    Path to cari.exe. Default: target\debug\cari.exe in the repository.
    A debug build is needed: an elevated release build ignores
    CARI_DATA_DIR (and the other test hooks).

.EXAMPLE
    cargo build
    .\scripts\e2e-vhd.ps1 -Exe target\debug\cari.exe
#>
param(
    [string]$Exe = (Join-Path $PSScriptRoot '..\target\debug\cari.exe')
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
    exit 2
}
$Exe = (Resolve-Path -LiteralPath $Exe).Path

# ---------------------------------------------------------------- helpers
$script:Results = New-Object System.Collections.Generic.List[object]

function Add-Result([string]$Name, [bool]$Ok, [string]$Detail) {
    $script:Results.Add([pscustomobject]@{ Name = $Name; Ok = $Ok; Detail = $Detail })
    if ($Ok) { $tag = 'PASS' } else { $tag = 'FAIL' }
    $line = "[$tag] $Name"
    if ($Detail) { $line += " - $Detail" }
    if ($Ok) { Write-Host $line -ForegroundColor Green } else { Write-Host $line -ForegroundColor Red }
}

# One argument quoted for CommandLineToArgvW.
function ConvertTo-Arg([string]$a) {
    if ($a.Length -gt 0 -and $a -notmatch '[\s"]') { return $a }
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.Append('"')
    $slashes = 0
    foreach ($c in $a.ToCharArray()) {
        if ($c -eq '\') { $slashes++; continue }
        if ($c -eq '"') { [void]$sb.Append('\' * (2 * $slashes + 1)) }
        elseif ($slashes) { [void]$sb.Append('\' * $slashes) }
        $slashes = 0
        [void]$sb.Append($c)
    }
    [void]$sb.Append('\' * (2 * $slashes))
    [void]$sb.Append('"')
    return $sb.ToString()
}

# Runs a program without a shell; stdout and stderr captured separately (so
# native stderr never turns into PowerShell errors). Returns Code, Out, Err, Ms.
function Invoke-Tool([string]$File, [string[]]$ArgList, [switch]$Utf8) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $File
    $psi.Arguments = (($ArgList | ForEach-Object { ConvertTo-Arg $_ }) -join ' ')
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    if ($Utf8) {
        $enc = New-Object System.Text.UTF8Encoding($false)
        $psi.StandardOutputEncoding = $enc
        $psi.StandardErrorEncoding = $enc
    }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $p = [Diagnostics.Process]::Start($psi)
    $outTask = $p.StandardOutput.ReadToEndAsync()
    $errTask = $p.StandardError.ReadToEndAsync()
    $p.WaitForExit()
    $sw.Stop()
    return [pscustomobject]@{
        Code = $p.ExitCode
        Out  = $outTask.Result
        Err  = $errTask.Result
        Ms   = [int]$sw.ElapsedMilliseconds
    }
}

function Invoke-Cari([string[]]$ArgList) {
    return Invoke-Tool $Exe $ArgList -Utf8
}

# The NDJSON hits of a cari run whose path is on the VHD.
function Get-VhdHits($Run) {
    $lines = @($Run.Out -split "`r?`n" | Where-Object { $_.Trim() -ne '' })
    if ($lines.Count -eq 0) { return @() }
    $all = ('[' + ($lines -join ',') + ']') | ConvertFrom-Json
    return @($all | Where-Object { $_.path.StartsWith($script:Root, [StringComparison]::OrdinalIgnoreCase) })
}

# Stderr lines about the VHD that are warnings or load/save errors.
function Get-VhdProblems($Run) {
    return @($Run.Err -split "`r?`n" | Where-Object {
        $_.StartsWith($script:Root, [StringComparison]::OrdinalIgnoreCase) -and
        ($_ -match 'warning|could not|journal')
    })
}

function Invoke-Diskpart([string[]]$Lines) {
    $file = Join-Path $env:TEMP ('cari-e2e-diskpart-' + [guid]::NewGuid().ToString('N') + '.txt')
    [IO.File]::WriteAllLines($file, $Lines, [Text.Encoding]::ASCII)
    try {
        return Invoke-Tool "$env:SystemRoot\System32\diskpart.exe" @('/s', $file)
    } finally {
        Remove-Item -LiteralPath $file -Force -ErrorAction SilentlyContinue
    }
}

function Dismount-TestVhd([string]$Vhdx) {
    if (-not (Test-Path -LiteralPath $Vhdx)) { return }
    $null = Invoke-Diskpart @("select vdisk file=`"$Vhdx`"", 'detach vdisk')
    for ($i = 0; $i -lt 10; $i++) {
        try { Remove-Item -LiteralPath $Vhdx -Force; return } catch { Start-Sleep -Milliseconds 500 }
    }
    Write-Warning "VHDX tidak dapat dipadam / could not be deleted: $Vhdx"
}

# Journal state from `fsutil usn queryjournal`: Id, First, Next (UInt64), or
# $null when the volume has no active journal. English labels first; on a
# localised fsutil, the first three hex values in order.
function Get-Journal {
    $r = Invoke-Tool "$env:SystemRoot\System32\fsutil.exe" @('usn', 'queryjournal', "$($script:Letter):")
    if ($r.Code -ne 0) { return $null }
    $id = $null; $first = $null; $next = $null
    foreach ($line in ($r.Out -split "`r?`n")) {
        if ($line -match '^\s*Usn Journal ID\s*:\s*0x([0-9a-fA-F]+)') { $id = $Matches[1] }
        elseif ($line -match '^\s*First Usn\s*:\s*0x([0-9a-fA-F]+)') { $first = $Matches[1] }
        elseif ($line -match '^\s*Next Usn\s*:\s*0x([0-9a-fA-F]+)') { $next = $Matches[1] }
    }
    if (-not ($id -and $first -and $next)) {
        $hex = @([regex]::Matches($r.Out, '0x([0-9a-fA-F]+)') | ForEach-Object { $_.Groups[1].Value })
        if ($hex.Count -lt 3) { return $null }
        $id = $hex[0]; $first = $hex[1]; $next = $hex[2]
    }
    return [pscustomobject]@{
        Id    = [Convert]::ToUInt64($id, 16)
        First = [Convert]::ToUInt64($first, 16)
        Next  = [Convert]::ToUInt64($next, 16)
    }
}

function Get-IndexTime {
    if (-not (Test-Path -LiteralPath $script:IndexFile)) { return $null }
    return (Get-Item -LiteralPath $script:IndexFile).LastWriteTimeUtc.Ticks
}

function New-TextFile([string]$Path, [string]$Text = 'cari') {
    [IO.File]::WriteAllText($Path, $Text)
}

function Get-FreeLetter {
    $used = @{}
    foreach ($d in [IO.DriveInfo]::GetDrives()) { $used[$d.Name.Substring(0, 1).ToUpper()] = $true }
    foreach ($d in (Get-PSDrive -PSProvider FileSystem)) { if ($d.Name.Length -eq 1) { $used[$d.Name.ToUpper()] = $true } }
    # Mapped network drives, even disconnected ones: `net use` and HKCU:\Network.
    $net = Invoke-Tool "$env:SystemRoot\System32\net.exe" @('use')
    foreach ($m in [regex]::Matches($net.Out, '(?m)\b([A-Za-z]):\s')) { $used[$m.Groups[1].Value.ToUpper()] = $true }
    if (Test-Path 'HKCU:\Network') {
        foreach ($k in (Get-ChildItem 'HKCU:\Network')) { $used[$k.PSChildName.ToUpper()] = $true }
    }
    # From Z down, away from letters that USB drives take.
    foreach ($c in [char[]]'ZYXWVUTSRQPONMLKJIHGFED') {
        if (-not $used.ContainsKey([string]$c)) { return [string]$c }
    }
    return $null
}

# ---------------------------------------------------------------- run
$vhdx = Join-Path $env:TEMP 'cari-e2e.vhdx'
$dataDir = Join-Path $env:TEMP ('cari-e2e-data-' + [guid]::NewGuid().ToString('N'))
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

    $dp = Invoke-Diskpart @(
        "create vdisk file=`"$vhdx`" maximum=512 type=expandable",
        "select vdisk file=`"$vhdx`"",
        'attach vdisk',
        'create partition primary',
        'format fs=ntfs quick label=CARIE2E',
        "assign letter=$($script:Letter)"
    )
    for ($i = 0; $i -lt 20 -and -not (Test-Path -LiteralPath $script:Root); $i++) { Start-Sleep -Milliseconds 500 }
    if ($dp.Code -ne 0 -or -not (Test-Path -LiteralPath $script:Root)) {
        $setupFailed = $true
        throw "diskpart failed (exit $($dp.Code)):`n$($dp.Out)`n$($dp.Err)"
    }

    $serial = (Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='$($script:Letter):'").VolumeSerialNumber
    if (-not $serial) { $setupFailed = $true; throw 'volume serial unknown' }
    New-Item -ItemType Directory -Path $dataDir | Out-Null
    # Elevated, cari keeps its index files in the protected indexer folder.
    $script:IndexFile = Join-Path (Join-Path $dataDir 'indexer') ('index-' + $serial.ToUpper().PadLeft(8, '0') + '.bin')

    # Environment for cari: fresh data folder, English messages, real volumes.
    $env:CARI_DATA_DIR = $dataDir
    $env:CARI_LANG = 'en'
    Remove-Item Env:\CARI_ROOTS -ErrorAction SilentlyContinue
    # A pipe no indexer listens on: the commands load the volumes here and
    # never ask a real indexer that may be running.
    $env:CARI_PIPE = 'cari-e2e-none-' + [guid]::NewGuid().ToString('N')

    # ------------------------------------------------------------ populate
    Write-Host 'Mengisi volum / populating the volume...'
    $VhdRoot = $script:Root
    $n = 0
    for ($d = 0; $d -lt 200; $d++) {
        $dir = Join-Path $VhdRoot ('f{0:D3}' -f $d)
        [void][IO.Directory]::CreateDirectory($dir)
        for ($k = 0; $k -lt 25; $k++) {
            New-TextFile (Join-Path $dir ('file{0:D4}.txt' -f $n))
            $n++
        }
    }

    $e = [string][char]0xE9
    $unicodeName = 'R' + $e + 'sum' + $e + ' ' + [char]0x65E5 + [char]0x672C + ' ' +
        [char]::ConvertFromUtf32(0x1F600) + '.txt'
    $unicodePath = Join-Path $VhdRoot $unicodeName
    New-TextFile $unicodePath

    # A path of exactly 300 characters: X:\ + 4 folders of 50 + a file name.
    $longPath = $VhdRoot.TrimEnd('\')
    for ($s = 1; $s -le 4; $s++) {
        $longPath += '\' + ('seg{0}-' -f $s) + ('a' * 45)
        [void][IO.Directory]::CreateDirectory('\\?\' + $longPath)
    }
    $stem = '\panjang-e2e-'
    $longPath += $stem + ('p' * (300 - $longPath.Length - $stem.Length - 4)) + '.txt'
    New-TextFile ('\\?\' + $longPath)

    [void][IO.Directory]::CreateDirectory((Join-Path $VhdRoot 'keras'))
    $hard1 = Join-Path $VhdRoot 'keras\pertama.txt'
    $hard2 = Join-Path $VhdRoot 'keras\kedua.txt'
    New-TextFile $hard1
    $hl = Invoke-Tool "$env:SystemRoot\System32\fsutil.exe" @('hardlink', 'create', $hard2, $hard1)

    $bigPath = Join-Path $VhdRoot 'besar.bin'
    $big = Invoke-Tool "$env:SystemRoot\System32\fsutil.exe" @('file', 'createnew', $bigPath, '52428800')

    $loopDir = Join-Path $VhdRoot 'gelung'
    [void][IO.Directory]::CreateDirectory($loopDir)
    New-TextFile (Join-Path $loopDir 'dalam-gelung.txt')
    $jn = Invoke-Tool "$env:SystemRoot\System32\cmd.exe" @('/c', 'mklink', '/J', (Join-Path $loopDir 'balik'), $loopDir)

    if ($hl.Code -ne 0 -or $big.Code -ne 0 -or $jn.Code -ne 0) {
        $setupFailed = $true
        throw "setup failed: hardlink $($hl.Code) $($hl.Out) / createnew $($big.Code) $($big.Out) / mklink $($jn.Code) $($jn.Out)$($jn.Err)"
    }
    # 5,000 files + Unicode + long path + 2 hard-link paths + one in the loop.
    $expectedTxt = 5000 + 1 + 1 + 2 + 1

    # ------------------------------------------------------------ 1 rescan
    Write-Host 'cari indeks-semula (semua volum / every volume)...'
    $r = Invoke-Cari @('indeks-semula')
    $st = Invoke-Cari @('status')
    $vhdLine = @($st.Out -split "`r?`n" | Where-Object { $_.StartsWith($VhdRoot, [StringComparison]::OrdinalIgnoreCase) })
    $ok = ($r.Code -eq 0) -and (Test-Path -LiteralPath $script:IndexFile) -and
        (@(Get-VhdProblems $r).Count -eq 0) -and ($vhdLine.Count -eq 1) -and
        ($vhdLine[0] -match '\bNTFS\b') -and ($vhdLine[0] -match '\bfast\b')
    Add-Result 'indeks-semula: index file written, VHD in fast mode' $ok `
        "exit $($r.Code), $($r.Ms) ms; status: $($vhdLine -join ' | '); $((Get-VhdProblems $r) -join ' | ')"

    # ------------------------------------------------------------ 2 ext:txt
    $r = Invoke-Cari @('cari', 'ext:txt', $VhdRoot, '--json', '--limit', '0')
    $hits = @(Get-VhdHits $r)
    $paths = @($hits | ForEach-Object { $_.path })
    Add-Result 'ext:txt count' (($r.Code -eq 0) -and ($hits.Count -eq $expectedTxt)) `
        "expected $expectedTxt, got $($hits.Count) (exit $($r.Code))"

    $ok = ($paths -contains $hard1) -and ($paths -contains $hard2)
    Add-Result 'hard link: both paths listed' $ok "$hard1, $hard2"

    # ------------------------------------------------------------ 3 size
    $r = Invoke-Cari @('cari', 'size:>40mb', $VhdRoot, '--json')
    $hits = @(Get-VhdHits $r)
    $ok = ($r.Code -eq 0) -and ($hits.Count -eq 1) -and ($hits[0].path -eq $bigPath) -and ($hits[0].size -eq 52428800)
    Add-Result 'size:>40mb finds the 50 MB file' $ok "got $(@($hits | ForEach-Object { "$($_.path) ($($_.size))" }) -join ', ')"

    # ------------------------------------------------------------ 4 Unicode
    $r = Invoke-Cari @('cari', ([string][char]0x65E5 + [char]0x672C), $VhdRoot, '--json')
    $hits = @(Get-VhdHits $r)
    $upper = 'R' + [char]0xC9 + 'SUM' + [char]0xC9
    $r2 = Invoke-Cari @('cari', $upper, $VhdRoot, '--json')
    $hits2 = @(Get-VhdHits $r2)
    $ok = ($r.Code -eq 0) -and ($hits.Count -eq 1) -and ($hits[0].path -eq $unicodePath) -and
        ($hits2.Count -eq 1) -and ($hits2[0].path -eq $unicodePath)
    Add-Result 'Unicode name found (CJK, and upper-case accented) and printed exactly' $ok `
        "CJK: $($hits.Count) hit(s), upper-case: $($hits2.Count) hit(s)"

    # ------------------------------------------------------------ 5 long path
    $r = Invoke-Cari @('cari', 'panjang-e2e', $VhdRoot, '--json')
    $hits = @(Get-VhdHits $r)
    $ok = ($r.Code -eq 0) -and ($hits.Count -eq 1) -and ($hits[0].path -ceq $longPath) -and ($longPath.Length -eq 300)
    Add-Result '300-character path found and printed exactly' $ok "length $($longPath.Length), $($hits.Count) hit(s)"

    # ------------------------------------------------------------ 6 junction
    $r = Invoke-Cari @('cari', 'dalam-gelung', $VhdRoot, '--json', '--limit', '0')
    $hits = @(Get-VhdHits $r)
    # path: matches the full path, so this is everything under the folder.
    $r2 = Invoke-Cari @('cari', 'path:gelung', $VhdRoot, '--json', '--limit', '0')
    $hits2 = @(Get-VhdHits $r2)
    # gelung, gelung\balik, gelung\dalam-gelung.txt: nothing seen through the junction.
    $ok = ($r.Code -eq 0) -and ($hits.Count -eq 1) -and ($hits2.Count -eq 3)
    Add-Result 'junction loop: not followed, no duplicates (fast mode)' $ok `
        "dalam-gelung: $($hits.Count) (want 1), under gelung: $($hits2.Count) (want 3)"

    # ------------------------------------------------------------ 7 metadata
    $meta = @('$mft', '$logfile', '$extend', '$usnjrnl', '$bitmap')
    $shownDefault = @()
    foreach ($m in $meta) {
        $r = Invoke-Cari @('cari', $m, $VhdRoot, '--json', '--limit', '0')
        if ($r.Code -eq 2) { $shownDefault += "$m (exit 2: $($r.Err.Trim()))" }
        $shownDefault += @(Get-VhdHits $r | ForEach-Object { $_.path })
    }
    Add-Result 'NTFS metadata hidden by default' ($shownDefault.Count -eq 0) ($shownDefault -join ', ')

    $r = Invoke-Cari @('cari', '$mft', $VhdRoot, '--json', '--semua', '--sistem')
    $hits = @(Get-VhdHits $r)
    $r2 = Invoke-Cari @('cari', '$logfile', $VhdRoot, '--json', '--semua', '--sistem')
    $hits2 = @(Get-VhdHits $r2)
    $ok = ($r.Code -eq 0) -and (@($hits | Where-Object { $_.path -eq ($VhdRoot + '$MFT') }).Count -eq 1) -and
        ($r2.Code -eq 0) -and (@($hits2 | Where-Object { $_.path -eq ($VhdRoot + '$LogFile') }).Count -eq 1)
    Add-Result 'NTFS metadata shown with --semua --sistem' $ok `
        "`$mft exit $($r.Code): $(@($hits | ForEach-Object { $_.path }) -join ', '); `$logfile exit $($r2.Code): $(@($hits2 | ForEach-Object { $_.path }) -join ', ')"

    # ------------------------------------------------------------ 8 catch-up
    # A few changes stay below the 5,000-record save threshold (load.rs), so
    # the journal is replayed and the index file must not be rewritten.
    $renOld = Join-Path $VhdRoot 'f000\file0000.txt'
    $renNew = Join-Path $VhdRoot 'f000\dinamai-semula.txt'
    $deleted = Join-Path $VhdRoot 'f001\file0025.txt'
    $created = Join-Path $VhdRoot 'baharu-e2e.txt'
    Rename-Item -LiteralPath $renOld -NewName 'dinamai-semula.txt'
    Remove-Item -LiteralPath $deleted
    New-TextFile $created
    $before = Get-IndexTime

    $rNew = Invoke-Cari @('cari', 'baharu-e2e', $VhdRoot, '--json')
    $rRen = Invoke-Cari @('cari', 'dinamai-semula', $VhdRoot, '--json')
    $rOld = Invoke-Cari @('cari', 'file0000.txt', $VhdRoot, '--json')
    $rDel = Invoke-Cari @('cari', 'file0025.txt', $VhdRoot, '--json')
    $after = Get-IndexTime
    $ok = (@(Get-VhdHits $rNew | Where-Object { $_.path -eq $created }).Count -eq 1) -and
        (@(Get-VhdHits $rRen | Where-Object { $_.path -eq $renNew }).Count -eq 1) -and
        (@(Get-VhdHits $rOld).Count -eq 0) -and (@(Get-VhdHits $rDel).Count -eq 0) -and
        ($rNew.Code -eq 0) -and ($before -ne $null) -and ($before -eq $after) -and
        (@(Get-VhdProblems $rNew).Count -eq 0)
    Add-Result 'catch-up: rename/delete/create seen, index file not rewritten' $ok `
        "index unchanged: $($before -eq $after); run time $($rNew.Ms) ms (all volumes)"

    $expectedTxt = $expectedTxt - 1 + 1   # one deleted, one created

    # ------------------------------------------------------------ 9 journal deleted
    # Designed behaviour (load.rs, journal.rs): the saved journal id no longer
    # matches, cari creates a new journal, rescans and saves; no warning.
    # /d (disable) with /n: fsutil returns only once the deletion has finished,
    # as it has for a user who deleted the journal while cari was not running.
    # While a deletion is still in progress the volume answers "delete in
    # progress", which cari treats as unavailable and warns about.
    $del = Invoke-Tool "$env:SystemRoot\System32\fsutil.exe" @('usn', 'deletejournal', '/d', '/n', "$($script:Letter):")
    for ($i = 0; $i -lt 60 -and (Get-Journal); $i++) { Start-Sleep -Milliseconds 500 }
    $gone = -not (Get-Journal)
    # A change made while there is no journal: only a rescan can see it.
    $noJournal = Join-Path $VhdRoot 'tanpa-jurnal.txt'
    New-TextFile $noJournal
    $expectedTxt += 1
    Start-Sleep -Milliseconds 1100
    $before = Get-IndexTime
    $r = Invoke-Cari @('cari', 'baharu-e2e', $VhdRoot, '--json')
    $after = Get-IndexTime
    $rNj = Invoke-Cari @('cari', 'tanpa-jurnal', $VhdRoot, '--json')
    $rAll = Invoke-Cari @('cari', 'ext:txt', $VhdRoot, '--json', '--limit', '0')
    $count = @(Get-VhdHits $rAll).Count
    $ok = ($del.Code -eq 0) -and $gone -and ($r.Code -eq 0) -and ($after -ne $before) -and
        (@(Get-VhdHits $r | Where-Object { $_.path -eq $created }).Count -eq 1) -and
        (@(Get-VhdHits $rNj | Where-Object { $_.path -eq $noJournal }).Count -eq 1) -and
        ($count -eq $expectedTxt) -and (@(Get-VhdProblems $r).Count -eq 0) -and ($null -ne (Get-Journal))
    Add-Result 'journal deleted: exit 0, rescan (index rewritten), no warning, journal recreated' $ok `
        "deletejournal exit $($del.Code), gone $gone, cari exit $($r.Code), rewritten $($after -ne $before), ext:txt $count/$expectedTxt; $((Get-VhdProblems $r) -join ' | ')"

    # ------------------------------------------------------------ 10 small journal
    # Shrink the journal, churn while cari is not running until its oldest
    # record is past the saved position, then cari must rescan (no catch-up
    # is possible), exit 0, and show correct results without a warning.
    $mk = Invoke-Tool "$env:SystemRoot\System32\fsutil.exe" @('usn', 'createjournal', 'm=1048576', 'a=131072', "$($script:Letter):")
    $null = Invoke-Cari @('cari', 'baharu-e2e', $VhdRoot, '--json')   # index position on the resized journal
    $j0 = Get-Journal
    $churnDir = Join-Path $VhdRoot 'kocak'
    [void][IO.Directory]::CreateDirectory($churnDir)
    # Changes whose journal records the wrap discards: a catch-up from the
    # saved position cannot see them, only a rescan can.
    $beforeWrap = Join-Path $churnDir 'sebelum-balut.txt'
    New-TextFile $beforeWrap
    $goneBeforeWrap = Join-Path $VhdRoot 'f002\file0050.txt'
    Remove-Item -LiteralPath $goneBeforeWrap
    $padA = 'a' * 200
    $padB = 'b' * 200
    $wrapped = $false
    $ops = 0
    while ($j0 -and -not $wrapped -and $ops -lt 40000) {
        for ($k = 0; $k -lt 500; $k++) {
            $p1 = Join-Path $churnDir ("$ops-$padA.txt")
            $p2 = Join-Path $churnDir ("$ops-$padB.txt")
            New-TextFile $p1
            [IO.File]::Move($p1, $p2)
            [IO.File]::Delete($p2)
            $ops++
        }
        $j = Get-Journal
        $wrapped = ($null -ne $j) -and (($j.Id -ne $j0.Id) -or ($j.First -gt $j0.Next))
    }
    $marker = Join-Path $churnDir 'selepas-balut.txt'
    New-TextFile $marker
    Start-Sleep -Milliseconds 1100
    $before = Get-IndexTime
    $r = Invoke-Cari @('cari', 'selepas-balut', $VhdRoot, '--json')
    $after = Get-IndexTime
    $rBw = Invoke-Cari @('cari', 'sebelum-balut', $VhdRoot, '--json')
    $rGw = Invoke-Cari @('cari', 'file0050.txt', $VhdRoot, '--json')
    $rAll = Invoke-Cari @('cari', 'ext:txt', $VhdRoot, '--json', '--limit', '0')
    $count = @(Get-VhdHits $rAll).Count
    # sebelum-balut and selepas-balut added, file0050 deleted; churn files gone.
    $expectedTxt = $expectedTxt + 1 + 1 - 1
    $bwHits = @(Get-VhdHits $rBw | Where-Object { $_.path -eq $beforeWrap }).Count
    $gwHits = @(Get-VhdHits $rGw).Count
    $ok = ($mk.Code -eq 0) -and $wrapped -and ($r.Code -eq 0) -and ($after -ne $before) -and
        (@(Get-VhdHits $r | Where-Object { $_.path -eq $marker }).Count -eq 1) -and
        ($bwHits -eq 1) -and ($gwHits -eq 0) -and
        ($count -eq $expectedTxt) -and (@(Get-VhdProblems $r).Count -eq 0)
    Add-Result 'small journal wrapped offline: exit 0, rescan, correct results, no warning' $ok `
        "createjournal exit $($mk.Code), wrapped $wrapped after $ops churn ops, cari exit $($r.Code), rewritten $($after -ne $before), sebelum-balut $bwHits (want 1), file0050 $gwHits (want 0), ext:txt $count/$expectedTxt; $((Get-VhdProblems $r) -join ' | ')"
}
catch {
    Add-Result 'script error' $false ($_ | Out-String).Trim()
}
finally {
    foreach ($k in $savedEnv.Keys) {
        if ($null -eq $savedEnv[$k]) { Remove-Item "Env:\$k" -ErrorAction SilentlyContinue }
        else { Set-Item "Env:\$k" $savedEnv[$k] }
    }
    Dismount-TestVhd $vhdx
    if (Test-Path -LiteralPath $dataDir) { Remove-Item -LiteralPath $dataDir -Recurse -Force -ErrorAction SilentlyContinue }
}

# ---------------------------------------------------------------- summary
$failed = @($script:Results | Where-Object { -not $_.Ok })
$passed = $script:Results.Count - $failed.Count
Write-Host ''
Write-Host "Ringkasan / Summary: $passed lulus / passed, $($failed.Count) gagal / failed"
if ($setupFailed) { exit 2 }
if ($failed.Count -gt 0 -or $script:Results.Count -eq 0) { exit 1 }
exit 0
