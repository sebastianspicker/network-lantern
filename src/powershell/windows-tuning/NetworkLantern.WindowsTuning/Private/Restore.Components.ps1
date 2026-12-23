function Restore-NetworkTuningRegistryFromBackup {
  [CmdletBinding(SupportsShouldProcess = $true)]
  [OutputType([pscustomobject])]
  param(
    [Parameter(Mandatory)][string]$BackupFolder,
    [Parameter(Mandatory)]$StagingSession,
    [Parameter(Mandatory)][hashtable]$Manifest
  )

  $approvedCount = 0
  $deniedCount = 0
  $failedCount = 0

  # Only values that Apply changes are restored. SystemProfile and AFD are backed up for
  # reference but never imported, so unrelated edits made after the backup stay intact.
  $tcpipQosBacked = $Manifest.Components.Contains('TcpipQos') -and [bool]$Manifest.Components['TcpipQos']
  if (-not $tcpipQosBacked) {
    Write-Warning -Message "This backup has no record of the Tcpip\QoS 'Do not use NLA' value (created by an older version or the export failed). That value was not restored; remove it manually if you want to undo local QoS marking."
    return Get-NetworkTuningRestoreComponentResult -Status 'Skipped' -Message 'Backup has no Tcpip QoS state; nothing restored.'
  }

  $registryArtifacts = @(
      @{ Path = (Join-Path -Path $BackupFolder -ChildPath $script:NetworkTuningBackupFileTcpipQos); Contract = 'TcpipQos' }
    ) | Where-Object { Test-Path -LiteralPath $_.Path -PathType Leaf }

  foreach ($artifact in $registryArtifacts) {
    Assert-NetworkTuningRestoreStagingConsumerInvariant -Session $StagingSession -Manifest $Manifest
    $validation = Test-NetworkTuningRegistryBackupFile -InFile $artifact.Path -ContractName $artifact.Contract
    if (-not $validation.IsApproved) {
      Write-Warning -Message ("Refusing to restore an unapproved registry backup: {0}" -f $validation.Message)
      return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message $validation.Message
    }
  }

  foreach ($artifact in $registryArtifacts) {
    if ($PSCmdlet.ShouldProcess($artifact.Path, 'Import registry file')) {
      Assert-NetworkTuningRestoreStagingConsumerInvariant -Session $StagingSession -Manifest $Manifest
      $approvedCount++
      if (-not (Import-NetworkTuningRegistryFile -InFile $artifact.Path -ContractName $artifact.Contract)) { $failedCount++ }
    } else {
      $deniedCount++
    }
  }

  if ($approvedCount -eq 0) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Skipped' -Message 'Registry restore skipped by ShouldProcess.'
  }

  if ($failedCount -gt 0 -or $deniedCount -gt 0) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'One or more registry keys failed to restore or were denied by ShouldProcess.'
  }

  return Get-NetworkTuningRestoreComponentResult -Status 'OK' -Message 'Registry values restored.'
}

function Restore-NetworkTuningNicFromBackup {
  [CmdletBinding(SupportsShouldProcess = $true)]
  [OutputType([pscustomobject])]
  param([Parameter(Mandatory)][string]$BackupFolder)

  $csv = Join-Path -Path $BackupFolder -ChildPath $script:NetworkTuningBackupFileNicAdvanced
  if (-not (Test-Path -LiteralPath $csv -PathType Leaf)) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Skipped' -Message 'NIC advanced backup file not found.'
  }

  $hadFailure = $false
  $skippedRows = $false
  $didWork = $false
  try {
    $physicalAdapters = @(Get-NetworkTuningCurrentPhysicalAdapterName)
    $data = @(Read-NetworkTuningBoundedTextFile -Path $csv -MaximumBytes $script:NetworkTuningMaxCsvBackupBytes | ConvertFrom-Csv -ErrorAction Stop)
    $firstRow = $data | Select-Object -First 1
    if (-not $firstRow -or -not ($firstRow.PSObject.Properties.Name -contains 'Adapter')) {
      Write-Warning -Message 'Could not restore network adapter settings because the backup file is missing or corrupted. Keep the current adapter settings or restore from another validated backup.'
      return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'NIC backup CSV is invalid.'
    }

    $adapters = $data | Select-Object -ExpandProperty Adapter -Unique
    foreach ($adapter in $adapters) {
      # Restore only what Apply changes; other properties may have been edited since the backup.
      $properties = @($data | Where-Object { $_.Adapter -eq $adapter -and $_.RegistryKeyword -in $script:NetworkTuningNicKeywordsTier1 })
      if ($properties.Count -eq 0) { continue }
      if ($adapter -notin $physicalAdapters) {
        $skippedRows = $true
        Write-Warning -Message ("NIC settings of adapter '{0}' were not restored because it is missing or not a physical adapter." -f $adapter)
        continue
      }
      foreach ($property in $properties) {
        try {
          if (-not [string]::IsNullOrEmpty($property.RegistryKeyword) -and [string]$property.RegistryValue -ceq 'System.String[]') {
            # Older backups serialized the value array as its type name; there is nothing valid to restore.
            Write-Warning -Message ("Skipping NIC property '{0}' on adapter '{1}': the backup holds no usable registry value." -f $property.RegistryKeyword, $adapter)
            continue
          }
          if (-not [string]::IsNullOrEmpty($property.RegistryKeyword) -and -not [string]::IsNullOrEmpty($property.RegistryValue)) {
            $current = @(Get-NetAdapterAdvancedProperty -Name $adapter -ErrorAction Stop |
                Where-Object { [string]$_.RegistryKeyword -ceq [string]$property.RegistryKeyword })
            if ($current.Count -eq 0) {
              $skippedRows = $true
              Write-Warning -Message ("NIC property '{0}' was not restored because adapter '{1}' no longer has it." -f $property.RegistryKeyword, $adapter)
              continue
            }
            if ($current.Count -eq 1 -and (@($current[0].RegistryValue) -join ';') -ceq [string]$property.RegistryValue) {
              continue
            }
            if ($PSCmdlet.ShouldProcess($adapter, ("Restore NIC advanced property keyword: {0}" -f $property.RegistryKeyword))) {
              $didWork = $true
              Set-NetAdapterAdvancedProperty -InputObject $current -RegistryValue ([string[]]($property.RegistryValue -split ';')) -NoRestart -ErrorAction Stop | Out-Null
            }
            continue
          }
        } catch {
          $hadFailure = $true
          Write-Warning -Message ("NIC property '{0}' on adapter '{1}' was not restored: {2}" -f $property.RegistryKeyword, $adapter, $_.Exception.Message)
        }
      }
    }
  } catch {
    Write-Warning -Message 'Something went wrong restoring network adapter settings. No further adapter changes were made; restore from another validated backup if needed.'
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'NIC advanced restore failed during CSV import or parsing.'
  }

  if ($hadFailure -or $skippedRows) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'One or more NIC properties were not restored.'
  }

  if (-not $didWork) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Skipped' -Message 'No NIC advanced property was changed (nothing differed, or ShouldProcess declined).'
  }

  return Get-NetworkTuningRestoreComponentResult -Status 'OK' -Message 'NIC advanced properties restored.'
}

function Restore-NetworkTuningRscFromBackup {
  [CmdletBinding(SupportsShouldProcess = $true)]
  [OutputType([pscustomobject])]
  param([Parameter(Mandatory)][string]$BackupFolder)

  $rscFile = Join-Path -Path $BackupFolder -ChildPath $script:NetworkTuningBackupFileRsc
  if (-not (Test-Path -LiteralPath $rscFile -PathType Leaf)) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Skipped' -Message 'RSC backup file not found.'
  }

  $didWork = $false
  $rowFailed = $false
  try {
    $physicalAdapters = @(Get-NetworkTuningCurrentPhysicalAdapterName)
    foreach ($row in @(Read-NetworkTuningBoundedTextFile -Path $rscFile -MaximumBytes $script:NetworkTuningMaxCsvBackupBytes | ConvertFrom-Csv -ErrorAction Stop)) {
      if ([string]::IsNullOrWhiteSpace($row.Name)) {
        continue
      }
      if ([string]$row.Name -notin $physicalAdapters) {
        $rowFailed = $true
        Write-Warning -Message ("RSC on adapter '{0}' was not restored because it is missing or not a physical adapter." -f $row.Name)
        continue
      }
      $ipv4Enabled = [string]$row.IPv4Enabled -ieq 'True'
      $ipv6Enabled = [string]$row.IPv6Enabled -ieq 'True'

      if ($PSCmdlet.ShouldProcess($row.Name, 'Restore NetAdapterRsc IPv4/IPv6 state')) {
        $didWork = $true
        # One failing adapter must not stop the others from being restored.
        try {
          if ($ipv4Enabled) {
            Enable-NetAdapterRsc -Name $row.Name -IPv4 -ErrorAction Stop | Out-Null
          } else {
            Disable-NetAdapterRsc -Name $row.Name -IPv4 -ErrorAction Stop | Out-Null
          }
          if ($ipv6Enabled) {
            Enable-NetAdapterRsc -Name $row.Name -IPv6 -ErrorAction Stop | Out-Null
          } else {
            Disable-NetAdapterRsc -Name $row.Name -IPv6 -ErrorAction Stop | Out-Null
          }
        } catch {
          $rowFailed = $true
          Write-Warning -Message ("Could not restore RSC on adapter '{0}': {1}" -f $row.Name, $_.Exception.Message)
        }
      }
    }
  } catch {
    Write-Warning -Message ("RSC state was not restored: {0}" -f $_.Exception.Message)
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'RSC restore failed.'
  }

  if ($rowFailed) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'RSC was not restored on one or more adapters.'
  }

  if (-not $didWork) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Skipped' -Message 'RSC restore skipped by ShouldProcess.'
  }

  return Get-NetworkTuningRestoreComponentResult -Status 'OK' -Message 'RSC state restored.'
}

function Restore-NetworkTuningPowerPlanFromBackup {
  [CmdletBinding(SupportsShouldProcess = $true)]
  [OutputType([pscustomobject])]
  param([Parameter(Mandatory)][string]$BackupFolder)

  $powerPlanFile = Join-Path -Path $BackupFolder -ChildPath $script:NetworkTuningBackupFilePowerplan
  if (-not (Test-Path -LiteralPath $powerPlanFile -PathType Leaf)) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Skipped' -Message 'Power plan backup file not found.'
  }

  $text = Read-NetworkTuningBoundedTextFile -Path $powerPlanFile -MaximumBytes 64
  $guid = Get-NetworkTuningGuidFromText -Text $text

  if (-not $guid) {
    Write-Warning -Message 'Could not restore your previous power plan: the backup file does not contain a valid plan ID. Your power plan was not changed.'
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'Power plan GUID missing or invalid.'
  }

  if (-not $PSCmdlet.ShouldProcess($guid, 'Restore power plan')) {
    return Get-NetworkTuningRestoreComponentResult -Status 'Skipped' -Message 'Power plan restore skipped by ShouldProcess.'
  }

  try {
    # Same unbraced form Apply passes to powercfg.
    $planId = $guid.Trim('{', '}')
    $null = & powercfg /S $planId 2>&1
    if ($LASTEXITCODE -ne 0) {
      Write-Warning -Message ("Could not restore your previous power plan. The saved plan may have been removed from this PC (error code {0})." -f $LASTEXITCODE)
      return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message ('powercfg /S exited with non-zero status.')
    }
  } catch {
    Write-Verbose -Message ("Power plan restore failed: {0}" -f $_.Exception.Message)
    return Get-NetworkTuningRestoreComponentResult -Status 'Warn' -Message 'Power plan restore threw an exception.'
  }

  return Get-NetworkTuningRestoreComponentResult -Status 'OK' -Message 'Power plan restored.'
}
