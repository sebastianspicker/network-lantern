function Invoke-NetworkPathTuning {
  <#
  .SYNOPSIS
    Applies, backs up, restores, or verifies the Network Lantern Windows tuning subset.

  .DESCRIPTION
    Exposes the documented Network Lantern tuning actions for QoS policy helpers,
    backup and restore, selected NIC power-saving settings, and power-plan selection.
    Real mutation requires elevation and remains experimental.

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

    [uint16[]]$UdpPorts = @(),

    [switch]$IncludeAppPolicies,

    [string[]]$AppPaths = @(),

    [ValidateSet('None', 'HighPerformance')]
    [string]$PowerPlan = 'None',

    [string]$BackupFolder = $script:NetworkTuningDefaultBackupFolder,

    [switch]$AllowUnsafeBackupFolder,

    [switch]$PassThru,

    [switch]$DryRun
  )

  $isWindowsRuntime = [System.Runtime.InteropServices.RuntimeInformation]::IsOSPlatform([System.Runtime.InteropServices.OSPlatform]::Windows)
  if (-not $isWindowsRuntime -and -not $DryRun) {
    throw 'Windows tuning workflows require Windows. Use -DryRun for preview on non-Windows hosts.'
  }

  if (-not $PSBoundParameters.ContainsKey('BackupFolder') -and $Action -eq 'Restore') {
    $newManifestPath = Join-Path -Path $script:NetworkTuningDefaultBackupFolder -ChildPath $script:NetworkTuningBackupFileManifest
    $legacyManifestPath = Join-Path -Path $script:NetworkTuningLegacyDefaultBackupFolder -ChildPath $script:NetworkTuningBackupFileManifest
    # An unreadable current folder may hold a backup, so it must not be bypassed for the legacy one.
    if (-not (Test-NetworkTuningBackupFolderUnreadable -Path $script:NetworkTuningDefaultBackupFolder) -and
        -not (Test-Path -LiteralPath $newManifestPath -PathType Leaf) -and
        (Test-Path -LiteralPath $legacyManifestPath -PathType Leaf)) {
      $BackupFolder = $script:NetworkTuningLegacyDefaultBackupFolder
    }
  }

  if ($Action -in @('Apply', 'Backup', 'Restore') -and [string]::IsNullOrWhiteSpace($BackupFolder)) {
    throw 'BackupFolder must not be empty.'
  }

  if ($Action -in @('Apply', 'Backup', 'Restore') -and ($isWindowsRuntime -or $BackupFolder -notmatch '^[A-Za-z]:')) {
    # .NET file APIs use the process directory, not the current location: resolve once through the provider.
    $BackupFolder = $PSCmdlet.GetUnresolvedProviderPathFromPSPath($BackupFolder)
  }

  if ($Action -in @('Apply', 'Backup', 'Restore') -and -not $AllowUnsafeBackupFolder -and
      (Test-NetworkTuningUnsafeBackupFolder -Path $BackupFolder)) {
    throw 'BackupFolder appears unsafe because it points to a sensitive system directory. Use -AllowUnsafeBackupFolder to override intentionally.'
  }

  if (-not $DryRun -and $Action -in @('Apply', 'Backup')) {
    $backupPathTrust = Test-NetworkTuningBackupWritePathTrust -BackupFolder $BackupFolder
    if (-not $backupPathTrust.IsTrusted) {
      throw "BackupFolder is not trusted for elevated writes: $($backupPathTrust.Message)"
    }
  }

  if (-not $DryRun -and $Action -ne 'Verify') {
    Assert-NetworkTuningAdministrator
  }

  # Single confirmation point for Apply and Restore. Internal mutators run with
  # -Confirm:$false so the user answers one prompt, not one per item. -WhatIf and a
  # declined prompt both end here without any mutation.
  $declined = $false
  if (-not $DryRun -and $Action -in @('Apply', 'Restore')) {
    $confirmTarget = if ($Action -eq 'Apply') { "tuning profile $TuningProfile" } else { "backup folder $BackupFolder" }
    $confirmAction = if ($Action -eq 'Apply') { "Apply tuning profile $TuningProfile" } else { "Restore from backup $BackupFolder" }
    if (-not $PSCmdlet.ShouldProcess($confirmTarget, $confirmAction)) {
      $declined = $true
    }
  }

  if (-not $DryRun -and -not $declined -and $Action -in @('Apply', 'Backup')) {
    New-NetworkTuningDirectory -Path $BackupFolder | Out-Null
  }

  $normalizedPorts = @($UdpPorts | Sort-Object -Unique)
  $normalizedApps = @($AppPaths | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
  $components = [ordered]@{}
  $warnings = [System.Collections.Generic.List[string]]::new()
  $success = $true

  if ($declined) {
    $skippedNames = if ($Action -eq 'Apply') {
      @('Backup', 'LocalQos', 'QosPortPolicies', 'QosAppPolicies', 'NicPowerSaving', 'PowerPlan')
    } else {
      @('Manifest', 'Registry', 'Qos', 'NicAdvanced', 'Rsc', 'PowerPlan')
    }
    foreach ($name in $skippedNames) { $components[$name] = 'Skipped' }
  } elseif ($Action -eq 'Backup') {
    $backupResult = Backup-NetworkTuningState -BackupFolder $BackupFolder -DryRun:$DryRun
    $backupStatus = Resolve-NetworkTuningRestoreStatus -Result $backupResult -DefaultIfNull 'OK'
    $components['Backup'] = $backupStatus
    $success = $backupStatus -ne 'Warn'
  } elseif ($Action -eq 'Restore') {
    # The cmdlet's ShouldProcess call above is the confirmation point: internal mutators must
    # not prompt per item (a prompt fails under -NonInteractive).
    $restoreStatus = Restore-NetworkTuningState -BackupFolder $BackupFolder -DryRun:$DryRun -Confirm:$false
    foreach ($name in $restoreStatus.Keys) {
      $components[$name] = $restoreStatus[$name]
      if ($restoreStatus[$name] -eq 'Warn') {
        $warnings.Add("Restore component '$name' completed with warning.") | Out-Null
        $success = $false
      }
    }
  } elseif ($Action -eq 'Verify') {
    $managedPolicies = @()
    $qosEnumerationAvailable = $true
    if (-not (Get-Command -Name Get-NetQosPolicy -ErrorAction SilentlyContinue)) {
      $warnings.Add('QoS verification is unavailable because Get-NetQosPolicy is not present on this platform.') | Out-Null
      $qosEnumerationAvailable = $false
      $success = $false
    }

    try {
      if ($qosEnumerationAvailable) {
        $managedPolicies = @(Get-NetworkTuningManagedQosPolicy -ErrorOnFailure | Select-Object -ExpandProperty Name)
      }
    } catch {
      $warnings.Add("Could not enumerate managed QoS policies: $($_.Exception.Message)") | Out-Null
      $qosEnumerationAvailable = $false
      $success = $false
    }

    $localQosEnabled = $null
    try {
      $localQosEnabled = [string](Get-ItemProperty -Path $script:NetworkTuningRegistryPathQos -Name 'Do not use NLA' -ErrorAction Stop).'Do not use NLA' -eq '1'
    } catch {
      $warnings.Add("Could not read the local QoS registry value: $($_.Exception.Message)") | Out-Null
      Write-Warning -Message ("Could not read the local QoS registry value; LocalQos is reported as Unknown. ({0})" -f $_.Exception.Message)
      $localQosEnabled = $null
    }

    $missingPorts = @()
    foreach ($port in $normalizedPorts) {
      $expectedNames = @(
        "$($script:NetworkTuningQosPortPrefix)$port",
        "NDS_QOS_PORT_$port"
      )
      if (@($expectedNames | Where-Object { $_ -in $managedPolicies }).Count -eq 0) {
        $missingPorts += $port
      }
    }

    $components['LocalQos'] = if ($localQosEnabled -eq $true) { 'OK' } elseif ($null -eq $localQosEnabled) { 'Unknown' } else { 'Warn' }
    if (-not $qosEnumerationAvailable) {
      $components['QosPolicies'] = 'Unknown'
    } elseif ($missingPorts.Count -eq 0) {
      $components['QosPolicies'] = 'OK'
    } else {
      $components['QosPolicies'] = 'Warn'
    }

    if ($missingPorts.Count -gt 0) {
      $warnings.Add("Missing managed QoS port policies for: $($missingPorts -join ', ')") | Out-Null
      $success = $false
    }

    if ($components['LocalQos'] -ne 'OK' -or $components['QosPolicies'] -ne 'OK') {
      $success = $false
    }

    if (-not $PassThru) {
      return
    }

    return [pscustomobject]@{
      Action          = $Action
      TuningProfile   = $TuningProfile
      DryRun          = [bool]$DryRun
      Success         = [bool]$success
      BackupFolder    = $BackupFolder
      ManagedPolicies = $managedPolicies
      MissingPorts    = $missingPorts
      Components      = $components
      Warnings        = @($warnings)
      Timestamp       = Get-Date
    }
  } else {
    # Reject input the backup format cannot record, so Apply never creates a policy Restore cannot handle.
    if (@($normalizedPorts | Where-Object { $_ -lt 1 }).Count -gt 0) {
      throw 'Refusing to apply tuning because UDP ports must be between 1 and 65535.'
    }
    if ($IncludeAppPolicies) {
      foreach ($path in $normalizedApps) {
        if (-not (Test-NetworkTuningLocalExecutablePath -Path $path)) {
          throw "Refusing to apply tuning because the application path is not an absolute local .exe path: $path"
        }
      }
    }
    $effectivePowerPlan = if ($PowerPlan -eq 'None' -and $TuningProfile -eq 'Measured') { 'HighPerformance' } else { $PowerPlan }

    # Keep the oldest verified backup so a repeated Apply cannot replace the original state;
    # only an explicit -Action Backup replaces it.
    $existingBackup = if ($DryRun) { $null } else { Read-NetworkTuningBackupManifest -BackupFolder $BackupFolder }
    if ($null -ne $existingBackup -and $existingBackup.Status -eq 'OK') {
      $backupStatus = 'OK'
      $warnings.Add("Kept the existing verified backup at $BackupFolder; run -Action Backup to replace it.") | Out-Null
    } elseif ($null -ne $existingBackup -and $existingBackup.Status -ne 'Missing') {
      throw "Refusing to apply tuning because the existing backup at $BackupFolder could not be verified ($($existingBackup.Status): $($existingBackup.Message)). Move it aside or run -Action Backup to replace it."
    } else {
      $backupResult = Backup-NetworkTuningState -BackupFolder $BackupFolder -DryRun:$DryRun
      $backupStatus = Resolve-NetworkTuningRestoreStatus -Result $backupResult -DefaultIfNull 'OK'
    }
    $components['Backup'] = $backupStatus
    if ($backupStatus -eq 'Warn') {
      $warnings.Add('Backup completed with warnings: one or more components failed.') | Out-Null
      $success = $false
    }

    # A successful backup command alone is insufficient: require the manifest,
    # expected artifacts, digests, and path trust checks to pass before any
    # mutating tuning helper is reached. Dry-run has no mutation to protect.
    if (-not $DryRun) {
      $backupVerification = Read-NetworkTuningBackupManifest -BackupFolder $BackupFolder
      if ($backupStatus -ne 'OK' -or $backupVerification.Status -ne 'OK') {
        $verificationMessage = if ($backupVerification.Status -eq 'Missing' -or [string]::IsNullOrWhiteSpace($backupVerification.Message)) {
          'Backup verification did not complete successfully.'
        } else {
          $backupVerification.Message
        }
        throw "Refusing to apply tuning because the backup was not verified: $verificationMessage"
      }

      # Neither component is ever legitimately empty, so false means it was not backed up.
      $verifiedComponents = $backupVerification.Manifest['Components']
      if (-not [bool]$verifiedComponents['QosPolicies']) {
        throw "Refusing to apply tuning because the backup at $BackupFolder holds no QoS policy state. Run -Action Backup to replace it."
      }
      if ($effectivePowerPlan -ne 'None' -and -not [bool]$verifiedComponents['PowerPlan']) {
        throw "Refusing to apply tuning because the backup at $BackupFolder holds no power plan state. Run -Action Backup to replace it."
      }
    }

    # Like the NIC filter, change "Do not use NLA" only when the verified backup can restore it
    # (a kept pre-schema-4 backup cannot).
    $nlaRestorable = $true
    if (-not $DryRun) {
      $nlaRestorable = ($verifiedComponents -is [System.Collections.IDictionary]) -and $verifiedComponents.Contains('TcpipQos') -and [bool]$verifiedComponents['TcpipQos']
    }

    if (-not $nlaRestorable) {
      $warnings.Add('"Do not use NLA" was not changed because the kept backup cannot restore it; run -Action Backup, then Apply again.') | Out-Null
      $components['LocalQos'] = 'Skipped'
    } else {
      try {
        $localQosResult = Enable-NetworkTuningLocalQosMarking -DryRun:$DryRun -Confirm:$false
        $components['LocalQos'] = if ($DryRun -or (Test-NetworkTuningActionDeclined -Result $localQosResult)) { 'Skipped' } else { 'OK' }
      } catch {
        $warnings.Add("LocalQos failed: $($_.Exception.Message)") | Out-Null
        $components['LocalQos'] = 'Warn'
        $success = $false
      }
    }

    if ($normalizedPorts.Count -gt 0) {
      try {
        $qosPortPoliciesSucceeded = $true
        $qosPortPoliciesAppliedCount = 0
        foreach ($port in $normalizedPorts) {
          $policyResult = New-NetworkTuningDscpPolicyByPort -Name ("{0}{1}" -f $script:NetworkTuningQosPortPrefix, $port) -PortStart $port -PortEnd $port -Dscp $Dscp -DryRun:$DryRun -Confirm:$false
          if ($false -eq $policyResult) { $qosPortPoliciesSucceeded = $false }
          elseif (-not (Test-NetworkTuningActionDeclined -Result $policyResult)) { $qosPortPoliciesAppliedCount++ }
        }
        $components['QosPortPolicies'] = if ($DryRun -or ($qosPortPoliciesSucceeded -and $qosPortPoliciesAppliedCount -eq 0)) { 'Skipped' } elseif ($qosPortPoliciesSucceeded) { 'OK' } else { 'Warn' }
        if (-not $DryRun -and -not $qosPortPoliciesSucceeded) {
          $warnings.Add('QosPortPolicies failed: one or more port policies could not be created.') | Out-Null
          $success = $false
        }
      } catch {
        $warnings.Add("QosPortPolicies failed: $($_.Exception.Message)") | Out-Null
        $components['QosPortPolicies'] = 'Warn'
        $success = $false
      }
    } else {
      $components['QosPortPolicies'] = 'Skipped'
    }

    if ($IncludeAppPolicies -and $normalizedApps.Count -gt 0) {
      try {
        $i = 0
        $qosAppPoliciesSucceeded = $true
        $qosAppPoliciesAppliedCount = 0
        foreach ($path in $normalizedApps) {
          $i++
          $appPolicyResult = New-NetworkTuningDscpPolicyByApp -Name ("{0}{1}" -f $script:NetworkTuningQosAppPrefix, $i) -ExePath $path -Dscp $Dscp -DryRun:$DryRun -Confirm:$false
          if ($false -eq $appPolicyResult) { $qosAppPoliciesSucceeded = $false }
          elseif (-not (Test-NetworkTuningActionDeclined -Result $appPolicyResult)) { $qosAppPoliciesAppliedCount++ }
        }
        $components['QosAppPolicies'] = if ($DryRun -or ($qosAppPoliciesSucceeded -and $qosAppPoliciesAppliedCount -eq 0)) { 'Skipped' } elseif ($qosAppPoliciesSucceeded) { 'OK' } else { 'Warn' }
        if (-not $DryRun -and -not $qosAppPoliciesSucceeded) {
          $warnings.Add('QosAppPolicies failed: one or more app policies could not be created.') | Out-Null
          $success = $false
        }
      } catch {
        $warnings.Add("QosAppPolicies failed: $($_.Exception.Message)") | Out-Null
        $components['QosAppPolicies'] = 'Warn'
        $success = $false
      }
    } else {
      $components['QosAppPolicies'] = 'Skipped'
    }

    if ($TuningProfile -eq 'Measured') {
      try {
        $nicResult = Set-NetworkTuningNicConfiguration -BackupFolder $BackupFolder -DryRun:$DryRun -Confirm:$false
        $components['NicPowerSaving'] = if ($DryRun -or (Test-NetworkTuningActionDeclined -Result $nicResult)) { 'Skipped' } elseif ($false -eq $nicResult) { 'Warn' } else { 'OK' }
        if (-not $DryRun -and $false -eq $nicResult) {
          $warnings.Add('NicPowerSaving failed: one or more NIC settings could not be changed.') | Out-Null
          $success = $false
        }
      } catch {
        $warnings.Add("NicPowerSaving failed: $($_.Exception.Message)") | Out-Null
        $components['NicPowerSaving'] = 'Warn'
        $success = $false
      }
    } else {
      $components['NicPowerSaving'] = 'Skipped'
    }

    if ($effectivePowerPlan -ne 'None') {
      try {
        $powerPlanResult = Set-NetworkTuningPowerPlan -PowerPlan $effectivePowerPlan -DryRun:$DryRun -Confirm:$false
        $components['PowerPlan'] = if ($DryRun -or (Test-NetworkTuningActionDeclined -Result $powerPlanResult)) { 'Skipped' } elseif ($false -eq $powerPlanResult) { 'Warn' } else { 'OK' }
        if (-not $DryRun -and $false -eq $powerPlanResult) {
          $warnings.Add('PowerPlan failed: the selected power plan could not be activated.') | Out-Null
          $success = $false
        }
      } catch {
        $warnings.Add("PowerPlan failed: $($_.Exception.Message)") | Out-Null
        $components['PowerPlan'] = 'Warn'
        $success = $false
      }
    } else {
      $components['PowerPlan'] = 'Skipped'
    }
  }

  if (-not $PassThru) {
    return
  }

  return [pscustomobject]@{
    Action              = $Action
    TuningProfile       = if ($Action -eq 'Apply') { $TuningProfile } else { $null }
    Dscp                = $Dscp
    UdpPorts            = $normalizedPorts
    IncludeAppPolicies  = [bool]$IncludeAppPolicies
    AppPaths            = $normalizedApps
    DryRun              = [bool]$DryRun
    Success             = [bool]$success
    BackupFolder        = if ($Action -in @('Apply', 'Backup', 'Restore')) { $BackupFolder } else { $null }
    Components          = $components
    Warnings            = @($warnings)
    Timestamp           = Get-Date
  }
}
