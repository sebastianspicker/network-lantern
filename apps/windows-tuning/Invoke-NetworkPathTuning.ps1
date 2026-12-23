<#
.SYNOPSIS
  Windows network tuning command for Network Lantern.

.DESCRIPTION
  Wraps the Windows tuning module with backup, apply, restore, and verify
  actions. Real mutation requires elevation and remains experimental.

.PARAMETER AllowUnsafeBackupFolder
  Override the backup-location pre-check for a path normally classified as a
  sensitive system directory. This does not bypass elevation or restore
  validation and is outside the supported alpha surface.
#>
[CmdletBinding(SupportsShouldProcess = $true, ConfirmImpact = 'High')]
param(
  [ValidateSet('Apply', 'Backup', 'Restore', 'Verify')]
  [string]$Action = 'Apply',

  [ValidateSet('Safe', 'Measured')]
  [string]$TuningProfile = 'Safe',

  [ValidateRange(0, 63)]
  [sbyte]$Dscp = 46,

  [string[]]$UdpPorts = @(),

  [switch]$IncludeAppPolicies,

  [string[]]$AppPaths = @(),

  [ValidateSet('None', 'HighPerformance')]
  [string]$PowerPlan = 'None',

  [string]$BackupFolder,

  [switch]$AllowUnsafeBackupFolder,

  [switch]$PassThru,

  [switch]$DryRun
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$manifestPath = Join-Path $repoRoot 'src/powershell/windows-tuning/NetworkLantern.WindowsTuning/NetworkLantern.WindowsTuning.psd1'
Import-Module -Name $manifestPath -Force

if ($PSBoundParameters.ContainsKey('UdpPorts')) {
  $PSBoundParameters['UdpPorts'] = [uint16[]]@(
    foreach ($entry in $UdpPorts) {
      foreach ($item in $entry.Split(',')) {
        $text = $item.Trim()
        if ($text -notmatch '^\d{1,5}$' -or [int]$text -lt 1 -or [int]$text -gt 65535) {
          throw "UdpPorts must contain port numbers between 1 and 65535: '$text'"
        }
        [uint16]$text
      }
    }
  )
}

if ($PSBoundParameters.ContainsKey('AppPaths')) {
  # Paths may contain commas, so split only where another drive path follows.
  $PSBoundParameters['AppPaths'] = [string[]]@($AppPaths | ForEach-Object { $_ -split ',(?=\s*[A-Za-z]:[\\/])' } | ForEach-Object { $_.Trim() })
}

$callerRequestedPassThru = [bool]$PassThru
$PSBoundParameters['PassThru'] = $true
$result = Invoke-NetworkPathTuning @PSBoundParameters

if ($callerRequestedPassThru) {
  $result
}

if ($null -eq $result -or -not [bool]$result.Success) {
  if (-not $callerRequestedPassThru) {
    # Without -PassThru nothing else tells the caller why the action failed.
    $reasons = @()
    if ($null -ne $result) {
      $reasons += @($result.Components.GetEnumerator() |
          Where-Object { $_.Value -notin @('OK', 'Skipped') } |
          ForEach-Object { "$($_.Key)=$($_.Value)" })
      $reasons += @($result.Warnings)
    }
    $detail = if ($reasons.Count -gt 0) { ": $($reasons -join '; ')" } else { '.' }
    [Console]::Error.WriteLine("Network path tuning $Action did not succeed$detail")
  }
  exit 1
}
