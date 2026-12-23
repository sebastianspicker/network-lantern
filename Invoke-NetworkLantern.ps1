[CmdletBinding()]
param(
  [ValidateSet('Triage', 'Path', 'Throughput', 'Baseline', 'WindowsTuning')][string]$Workflow = 'Triage',
  [string]$ProfilePath,
  [string[]]$HostsIPv4,
  [string[]]$HostsIPv6,
  [string[]]$Protocols,
  [string[]]$Rounds,
  [string]$IperfTarget,
  [ValidateRange(1, 65535)][int]$IperfPort = 5201,
  [ValidateSet('TCP', 'UDP', 'Both')][string]$ThroughputProtocol = 'Both',
  [ValidateRange(0, 1000000)][int]$ThroughputMaxTotalTests = 0,
  [ValidateSet('Apply', 'Backup', 'Restore', 'Verify')][string]$TuningAction = 'Apply',
  [ValidateSet('Safe', 'Measured')][string]$TuningProfile = 'Safe',
  [string[]]$UdpPorts,
  [switch]$IncludeAppPolicies,
  [string[]]$AppPaths,
  [string]$OutRoot,
  [switch]$SkipPathping,
  [switch]$DryRun,
  [switch]$Quiet
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$workflowModule = Join-Path $PSScriptRoot 'src/powershell/workflow/NetworkLantern.Workflow/NetworkLantern.Workflow.psd1'
$applicationSupport = Join-Path $PSScriptRoot 'apps/workflow/Private/WorkflowApplication.ps1'

try {
  Import-Module -Name $workflowModule -Force -ErrorAction Stop
  . $applicationSupport

  # Under pwsh -File a comma list arrives as one string: split it here.
  foreach ($name in @('HostsIPv4', 'HostsIPv6', 'Protocols', 'Rounds')) {
    if ($PSBoundParameters.ContainsKey($name) -and $null -ne $PSBoundParameters[$name]) {
      $PSBoundParameters[$name] = [string[]]@($PSBoundParameters[$name] | ForEach-Object { $_.Split(',') } | ForEach-Object { $_.Trim() })
    }
  }
  if ($PSBoundParameters.ContainsKey('AppPaths') -and $null -ne $AppPaths) {
    # Paths may contain commas, so split only where another drive path follows.
    $PSBoundParameters['AppPaths'] = [string[]]@($AppPaths | ForEach-Object { $_ -split ',(?=\s*[A-Za-z]:[\\/])' } | ForEach-Object { $_.Trim() })
  }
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

  $planParameters = @{}
  foreach ($parameterName in @($PSBoundParameters.Keys)) {
    $planParameters[$parameterName] = $PSBoundParameters[$parameterName]
  }
  $planParameters['OutRoot'] = if ([string]::IsNullOrWhiteSpace($OutRoot)) {
    Join-Path $PSScriptRoot 'artifacts'
  } else {
    $PSCmdlet.GetUnresolvedProviderPathFromPSPath($OutRoot)
  }
  $planParameters['ExplicitParameters'] = $PSBoundParameters

  $workflowPlan = New-NetworkLanternWorkflowPlan @planParameters
  foreach ($step in @($workflowPlan.Steps)) {
    $childStatus = Invoke-NetworkLanternCapabilityChild -Step $step -RepositoryRoot $PSScriptRoot
    if ($null -eq $childStatus) {
      throw "Workflow capability '$($step.Capability)' did not return a process exit status."
    }
    if ($childStatus -ne 0) {
      exit ([int]$childStatus)
    }
  }
  exit 0
} catch {
  [Console]::Error.WriteLine($_.Exception.Message)
  exit 1
}
