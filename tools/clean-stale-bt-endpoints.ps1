<#
.SYNOPSIS
    Removes stale ("not present") Bluetooth audio endpoint entries that Windows
    keeps in the MMDevices registry.

.DESCRIPTION
    Every time a Bluetooth headset is set up through a different driver path
    (bthenum, bthhfenum, or a vendor offload stack such as Intel Smart Sound
    Bluetooth offload), Windows records a new audio endpoint and keeps the old
    one as "not present". This script finds those leftovers with the QuickPods
    probe and deletes their registry keys.

    Only endpoints that are "not present" AND hang off a Bluetooth driver are
    touched; active, unplugged, disabled and non-Bluetooth endpoints are left alone.
    Windows recreates an endpoint when it is needed again (per-endpoint settings
    such as volume or spatial sound start from defaults then).

    Dry run by default. With -Apply (from an elevated PowerShell) it first exports
    every key to tools\backup\<timestamp>\ ; restore one with: reg import <file>.reg

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File tools\clean-stale-bt-endpoints.ps1
    powershell -ExecutionPolicy Bypass -File tools\clean-stale-bt-endpoints.ps1 -Apply
#>
param([switch]$Apply)

$ErrorActionPreference = 'Stop'

$probe = Join-Path $PSScriptRoot '..\probe\bin\quickpods-probe.exe'
if (-not (Test-Path $probe)) { throw "Build the probe first: probe\build.cmd" }

$base = 'HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio'
$dump = & $probe dump
$stale = @()
for ($i = 0; $i -lt $dump.Count; $i++) {
    if ($dump[$i] -notmatch '^\[not present\] (.*)$') { continue }
    $name = $matches[1]
    $id = $dump[$i + 1] -replace '^\s+endpoint\s+', ''
    $filter = $dump[$i + 4] -replace '^\s+filter\s+', ''
    # bthenum = A2DP, bthhfenum = HFP, intcbt* = Intel Smart Sound Bluetooth offload
    if ($filter -notmatch '\\\\\?\\(bthenum|bthhfenum)#|\\intcbt') { continue }

    if ($id.StartsWith('{0.0.0.')) { $flow = 'Render' }
    elseif ($id.StartsWith('{0.0.1.')) { $flow = 'Capture' }
    else { continue }
    $guid = $id.Substring($id.IndexOf('}.') + 2)
    $stale += [pscustomobject]@{ Flow = $flow; Name = $name; Key = "$base\$flow\$guid" }
}

if ($stale.Count -eq 0) {
    Write-Host 'No stale Bluetooth audio endpoints found.'
    return
}

$stale | Sort-Object Name | Format-Table Flow, Name, Key -AutoSize | Out-String -Width 300 | Write-Host
Write-Host ("{0} stale Bluetooth audio endpoint(s)." -f $stale.Count)

if (-not $Apply) {
    Write-Host 'Dry run: nothing was changed. Run again with -Apply from an elevated PowerShell to delete them.'
    return
}

$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) { throw 'Deleting needs an elevated PowerShell (Run as administrator).' }

# By default only NT SERVICE\AudioEndpointBuilder may delete these keys; Administrators
# can read and set values but not delete. Check before stopping audio for nothing.
$probeKey = 'Registry::' + $stale[0].Key
$canDelete = (Get-Acl $probeKey).Access | Where-Object {
    $_.IdentityReference -match 'Administrators$' -and $_.AccessControlType -eq 'Allow' -and
    ($_.RegistryRights -band [Security.AccessControl.RegistryRights]::Delete)
}
if (-not $canDelete) {
    throw ('Administrators have no Delete right on {0}. Windows reserves it for the ' +
           'AudioEndpointBuilder service; deleting would require taking ownership of each key first.') -f $stale[0].Key
}

$backup = Join-Path $PSScriptRoot ('backup\' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
New-Item -ItemType Directory -Path $backup -Force | Out-Null

# The endpoint builder caches these keys, so it is stopped while they are deleted
# (this briefly stops all audio).
Write-Host 'Stopping audio services...'
Stop-Service -Name AudioEndpointBuilder -Force
$deleted = 0
$failed = 0
try {
    $n = 0
    foreach ($e in $stale) {
        $n++
        $file = Join-Path $backup ('{0:D3}-{1}.reg' -f $n, $e.Flow)
        & reg.exe export $e.Key $file /y | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Write-Warning ("backup failed, skipped: {0}" -f $e.Key)
            $failed++
            continue
        }
        & reg.exe delete $e.Key /f 2>&1 | Out-Null
        if ($LASTEXITCODE -eq 0) { $deleted++ }
        else {
            Write-Warning ("delete failed: {0}" -f $e.Key)
            $failed++
        }
    }
}
finally {
    Write-Host 'Starting audio services...'
    Start-Service -Name AudioEndpointBuilder
    Start-Service -Name Audiosrv
}

Write-Host ("Deleted {0}, failed {1}. Backup: {2}" -f $deleted, $failed, $backup)
