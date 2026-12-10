# Public wrappers retain the module contract. Each resolves an operator input
# once, then delegates the operation to the resolution-aware private core.

function Remove-Iperf3Profile {
  [CmdletBinding(SupportsShouldProcess = $true)]
  [OutputType([bool])]
  param(
    [Parameter(Mandatory)][string]$ProfileName,
    [string]$ProfilesFile,
    [switch]$StrictConfiguration
  )
  $default = if (-not $PSBoundParameters.ContainsKey('ProfilesFile')) { 'Default' } else { $null }
  $resolution = Resolve-ProfilesFilePath -ProfilesFile $ProfilesFile -Provenance $default
  if (-not $PSCmdlet.ShouldProcess($resolution.Path, "Remove iperf3 profile '$ProfileName'")) { return $false }
  return Remove-Iperf3ProfileCore -ProfileName $ProfileName -Resolution $resolution -StrictConfiguration:$StrictConfiguration
}
