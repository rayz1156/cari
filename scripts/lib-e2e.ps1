<#
.SYNOPSIS
    Fungsi bersama ujian hujung ke hujung Cari pada VHDX.
    Helpers shared by Cari's VHDX end-to-end scripts.

.DESCRIPTION
    Dot-source this file (`. (Join-Path $PSScriptRoot 'lib-e2e.ps1')`) from
    scripts\e2e-vhd.ps1 and scripts\e2e-indexer.ps1. It only defines
    functions and the result list; it runs nothing.

    The calling script sets $script:Root (the VHD's root, such as "Z:\")
    before using Get-VhdHits or Get-VhdProblems.

    Plain ASCII on purpose, like the scripts that use it.
#>

$script:Results = New-Object System.Collections.Generic.List[object]

# Whether this PowerShell runs elevated (as administrator).
function Test-IsAdmin {
    $principal = New-Object Security.Principal.WindowsPrincipal(
        [Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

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

# Creates a 512 MB dynamic VHDX at $Vhdx, attaches it, formats it NTFS with
# the label $Label and gives it $Letter. Returns the diskpart run (Code, Out,
# Err); the caller checks Code and that the root appeared.
function New-TestVhd([string]$Vhdx, [string]$Letter, [string]$Label) {
    $dp = Invoke-Diskpart @(
        "create vdisk file=`"$Vhdx`" maximum=512 type=expandable",
        "select vdisk file=`"$Vhdx`"",
        'attach vdisk',
        'create partition primary',
        "format fs=ntfs quick label=$Label",
        "assign letter=$Letter"
    )
    for ($i = 0; $i -lt 20 -and -not (Test-Path -LiteralPath "$($Letter):\"); $i++) { Start-Sleep -Milliseconds 500 }
    return $dp
}

# Prints the summary line; returns the number of failed checks.
function Write-Summary {
    $failed = @($script:Results | Where-Object { -not $_.Ok })
    $passed = $script:Results.Count - $failed.Count
    Write-Host ''
    Write-Host "Ringkasan / Summary: $passed lulus / passed, $($failed.Count) gagal / failed"
    return $failed.Count
}

# Whether $Exe drops the test hooks when run from this (elevated) shell:
# runs `--version` with CARI_PIPE, CARI_DATA_DIR and CARI_ROOTS set to
# harmless values and looks for "ignored (elevated)" on stderr. An elevated
# release build drops them; a debug or e2e build keeps them. The caller's
# values are restored.
function Test-HooksIgnored([string]$Exe) {
    $names = 'CARI_PIPE', 'CARI_DATA_DIR', 'CARI_ROOTS'
    $saved = @{}
    foreach ($n in $names) { $saved[$n] = [Environment]::GetEnvironmentVariable($n, 'Process') }
    try {
        $env:CARI_PIPE = 'cari-e2e-preflight'
        $env:CARI_DATA_DIR = $env:TEMP
        $env:CARI_ROOTS = $env:TEMP
        $r = Invoke-Tool $Exe @('--version') -Utf8
    } finally {
        foreach ($n in $names) { [Environment]::SetEnvironmentVariable($n, $saved[$n], 'Process') }
    }
    return ($r.Err -match 'ignored \(elevated\)')
}

# Exits 2 with a message in both languages when $Exe ignores the test hooks.
function Assert-HooksHonoured([string]$Exe) {
    if (Test-HooksIgnored $Exe) {
        [Console]::Error.WriteLine("Binaan ini mengabaikan cangkuk ujian (CARI_PIPE, CARI_DATA_DIR, CARI_ROOTS) apabila dijalankan sebagai pentadbir: $Exe")
        [Console]::Error.WriteLine('Guna binaan debug atau e2e: cargo build / cargo build --profile e2e')
        [Console]::Error.WriteLine("This build ignores the test hooks (CARI_PIPE, CARI_DATA_DIR, CARI_ROOTS) when elevated: $Exe")
        [Console]::Error.WriteLine('Use a debug or e2e build: cargo build / cargo build --profile e2e')
        exit 2
    }
}
