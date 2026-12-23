function Backup-NetworkTuningState {
  [CmdletBinding(SupportsShouldProcess = $true)]
  [OutputType([pscustomobject])]
  param(
    [Parameter(Mandatory)]
    [string]$BackupFolder,

    [Parameter()]
    [switch]$DryRun
  )

  Write-NetworkTuningInformation -Message 'Backing up current state ...'
  if ($DryRun) {
    Write-NetworkTuningInformation -Message '[DryRun] Skip backup (no writes).'
    return Get-NetworkTuningRestoreComponentResult -Status 'Skipped' -Message 'Backup skipped (DryRun).'
  }

  $backupPathTrust = Test-NetworkTuningBackupWritePathTrust -BackupFolder $BackupFolder
  if (-not $backupPathTrust.IsTrusted) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message ("Backup blocked because the destination is not trusted: {0}" -f $backupPathTrust.Message)
  }

  if (-not $PSCmdlet.ShouldProcess($BackupFolder, 'Write backup artifacts')) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Skipped' -Message 'Backup skipped by ShouldProcess.'
  }

  New-NetworkTuningDirectory -Path $BackupFolder | Out-Null
  $backupPathTrust = Test-NetworkTuningBackupWritePathTrust -BackupFolder $BackupFolder
  if (-not $backupPathTrust.IsTrusted) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message ("Backup blocked because the destination changed after creation: {0}" -f $backupPathTrust.Message)
  }
  Assert-NetworkTuningBackupWriteNamespace -BackupFolder $BackupFolder
  $manifest = @{
    Timestamp  = (Get-Date -Format 'o')
    Components = @{}
  }
  $metadata = Get-NetworkTuningBackupManifestMetadata
  foreach ($key in $metadata.Keys) {
    $manifest[$key] = $metadata[$key]
  }

  # Read every component before the first publication, so a failed read leaves an older bundle intact.
  $failedComponents = [System.Collections.Generic.List[string]]::new()

  # Apply sets 'Do not use NLA' under Tcpip\QoS; TcpipQos records its value (or absence) so Restore can undo it.
  $registryContractNames = @('SystemProfile', 'AfdParameters', 'TcpipQos')
  $registrySnapshots = @{}
  foreach ($contractName in $registryContractNames) {
    $contract = Get-NetworkTuningRegistryBackupContract -Name $contractName
    try {
      $registrySnapshots[$contractName] = @(Get-NetworkTuningRegistryBackupLines -RegistryPath $contract.RegistryPath)
    } catch {
      Write-Warning -Message ("Could not back up registry key '{0}': {1}" -f $contract.RegistryPath, $_.Exception.Message)
      $failedComponents.Add($contractName)
    }
  }

  $qosSpecs = @()
  try {
    # Record only owned policies: Restore removes stale owned names and never removes generic ones.
    $policies = @(Get-NetworkTuningManagedQosPolicy -ErrorOnFailure | Where-Object { Test-NetworkTuningManagedQosPolicyName -Name ([string]$_.Name) -OwnedOnly })
    if ($policies.Count -eq 0) {
      Write-Verbose -Message 'No QoS policies found to backup.'
    } else {
      $qosSpecs = @($policies | ForEach-Object { ConvertTo-NetworkTuningQosBackupSpec -Item $_ })
    }
  } catch {
    Write-Warning -Message ("Could not back up your current QoS (network priority) settings. ({0})" -f $_.Exception.Message)
    $failedComponents.Add('QosPolicies')
  }

  $rows = @()
  try {
    $rows = @(
      foreach ($n in (Get-NetworkTuningPhysicalUpAdapter)) {
        try {
          Get-NetAdapterAdvancedProperty -Name $n.Name -ErrorAction Stop |
            Select-Object @{ Name = 'Adapter'; Expression = { $n.Name } }, DisplayName, RegistryKeyword, DisplayValue, @{ Name = 'RegistryValue'; Expression = { @($_.RegistryValue) -join ';' } }
        } catch {
          # An adapter without advanced properties is empty; a missing cmdlet or any other error is a failure.
          if ($_.CategoryInfo.Category -ne 'ObjectNotFound' -or $_.Exception -is [System.Management.Automation.CommandNotFoundException]) { throw }
        }
      }
    )
    # A keyword row without a registry value cannot be restored (and the restore validator
    # rejects it), so leave it out instead of invalidating the whole backup.
    $unrestorableRows = @($rows | Where-Object {
        -not [string]::IsNullOrWhiteSpace([string]$_.RegistryKeyword) -and [string]::IsNullOrWhiteSpace([string]$_.RegistryValue)
      })
    if ($unrestorableRows.Count -gt 0) {
      foreach ($unrestorableRow in $unrestorableRows) {
        Write-Warning -Message ("Skipping NIC property '{0}' on adapter '{1}' in the backup: it has no registry value and cannot be restored." -f $unrestorableRow.RegistryKeyword, $unrestorableRow.Adapter)
      }
      $rows = @($rows | Where-Object { $unrestorableRows -notcontains $_ })
    }
  } catch {
    Write-Warning -Message ("Could not back up your network adapter settings. ({0})" -f $_.Exception.Message)
    $failedComponents.Add('NicAdvanced')
  }

  $rscRows = @()
  try {
    try {
      $rscRows = @(Get-NetAdapterRsc -ErrorAction Stop | Select-Object Name, IPv4Enabled, IPv6Enabled)
    } catch {
      if ($_.CategoryInfo.Category -ne 'ObjectNotFound' -or $_.Exception -is [System.Management.Automation.CommandNotFoundException]) { throw }
    }
    if ($rscRows.Count -gt 0) {
      # The restore validator accepts physical adapters only (not vEthernet or team adapters).
      $physicalAdapters = @(Get-NetworkTuningCurrentPhysicalAdapterName)
      $rscRows = @($rscRows | Where-Object { [string]$_.Name -in $physicalAdapters })
    }
  } catch {
    Write-Warning -Message ("Could not back up your RSC settings. ({0})" -f $_.Exception.Message)
    $failedComponents.Add('NicRsc')
  }

  $powerPlanGuid = $null
  try {
    $powerPlanOutput = & powercfg /GetActiveScheme 2>&1
    if ($LASTEXITCODE -eq 0 -and $powerPlanOutput) {
      $text = $powerPlanOutput -join "`n"
      $powerPlanGuid = Get-NetworkTuningGuidFromText -Text $text
    }
  } catch {
    Write-Verbose -Message ("Power plan snapshot failed: {0}" -f $_.Exception.Message)
  }
  if (-not $powerPlanGuid) { $failedComponents.Add('PowerPlan') }

  if ($failedComponents.Count -gt 0) {
    Write-Warning -Message ("No backup was written because these components could not be read: {0}" -f ($failedComponents -join ', '))
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'One or more backup components failed.'
  }

  try {
    foreach ($contractName in $registryContractNames) {
      $contract = Get-NetworkTuningRegistryBackupContract -Name $contractName
      $registryPublished = Invoke-NetworkTuningBackupArtifactPublication -BackupFolder $BackupFolder -FileName $contract.ArtifactName -WriteTemporary {
        param($temporaryPath)
        Export-NetworkTuningRegistryKey -RegistryPath $contract.RegistryPath -OutFile $temporaryPath -Lines $registrySnapshots[$contractName]
      }
      $manifest.Components[$contractName] = [bool]$registryPublished
      if (-not $registryPublished) { $failedComponents.Add($contractName) }
    }

    $qosPublished = Invoke-NetworkTuningBackupArtifactPublication -BackupFolder $BackupFolder -FileName $script:NetworkTuningBackupFileQosOurs -WriteTemporary {
      param($temporaryPath)
      if ($qosSpecs.Count -eq 0) {
        Export-CliXml -LiteralPath $temporaryPath -InputObject ([System.Collections.ArrayList]::new())
      } else {
        Export-CliXml -LiteralPath $temporaryPath -InputObject $qosSpecs
      }
    }
    $manifest.Components['QosPolicies'] = [bool]$qosPublished
    if (-not $qosPublished) { $failedComponents.Add('QosPolicies') }

    # No advanced properties or RSC rows (VM, Wi-Fi): a valid empty backup, nothing to restore.
    $manifest.Components['NicAdvanced'] = $false
    if ($rows.Count -gt 0) {
      $nicPublished = Invoke-NetworkTuningBackupArtifactPublication -BackupFolder $BackupFolder -FileName $script:NetworkTuningBackupFileNicAdvanced -WriteTemporary {
        param($temporaryPath)
        $rows | Export-Csv -NoTypeInformation -LiteralPath $temporaryPath
      }
      $manifest.Components['NicAdvanced'] = [bool]$nicPublished
      if (-not $nicPublished) { $failedComponents.Add('NicAdvanced') }
    } else {
      Write-Verbose -Message 'No NIC advanced properties found; recording NicAdvanced as empty.'
    }

    $manifest.Components['NicRsc'] = $false
    if ($rscRows.Count -gt 0) {
      $rscPublished = Invoke-NetworkTuningBackupArtifactPublication -BackupFolder $BackupFolder -FileName $script:NetworkTuningBackupFileRsc -WriteTemporary {
        param($temporaryPath)
        $rscRows | Export-Csv -NoTypeInformation -LiteralPath $temporaryPath
      }
      $manifest.Components['NicRsc'] = [bool]$rscPublished
      if (-not $rscPublished) { $failedComponents.Add('NicRsc') }
    } else {
      Write-Verbose -Message 'No RSC rows found; recording NicRsc as empty.'
    }

    # The power-plan artifact validator requires the unbraced GUID form.
    $powerPlanPublished = Write-NetworkTuningBackupTextArtifact -BackupFolder $BackupFolder -FileName $script:NetworkTuningBackupFilePowerplan -Content $powerPlanGuid.Trim('{', '}')
    $manifest.Components['PowerPlan'] = [bool]$powerPlanPublished
    if (-not $powerPlanPublished) { $failedComponents.Add('PowerPlan') }

    if ($failedComponents.Count -gt 0) {
      Write-Warning -Message ("The backup summary was not written because these components failed: {0}" -f ($failedComponents -join ', '))
      return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'One or more backup components failed.'
    }

    # A leftover file of a now-empty component would invalidate the bundle: remove that one file.
    $staleFileNames = @()
    if ($rows.Count -eq 0) { $staleFileNames += $script:NetworkTuningBackupFileNicAdvanced }
    if ($rscRows.Count -eq 0) { $staleFileNames += $script:NetworkTuningBackupFileRsc }
    foreach ($staleFileName in $staleFileNames) {
      Assert-NetworkTuningBackupWriteNamespace -BackupFolder $BackupFolder
      $stalePath = Join-Path -Path $BackupFolder -ChildPath $staleFileName
      if (Test-Path -LiteralPath $stalePath -PathType Leaf) {
        Remove-NetworkTuningPublicationPath -Path $stalePath
      }
    }
  } catch {
    Write-Warning -Message ("Could not write the backup: {0}" -f $_.Exception.Message)
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'One or more backup components failed.'
  }

  Assert-NetworkTuningBackupWriteNamespace -BackupFolder $BackupFolder
  $manifest.ArtifactDigests = Get-NetworkTuningBackupArtifactDigests -BackupFolder $BackupFolder -Manifest $manifest
  $manifestPublished = Write-NetworkTuningBackupTextArtifact -BackupFolder $BackupFolder -FileName $script:NetworkTuningBackupFileManifest -Content ($manifest | ConvertTo-Json -Depth 5)
  if (-not $manifestPublished) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'Backup summary could not be published securely.'
  }

  $backupVerification = Read-NetworkTuningBackupManifest -BackupFolder $BackupFolder
  if ($backupVerification.Status -ne 'OK') {
    Write-Warning -Message ("Backup verification failed: {0}" -f $backupVerification.Message)
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'One or more backup components failed.'
  }

  return Get-NetworkTuningRestoreComponentResult -Status 'OK' -Message 'Backup completed successfully.'
}
