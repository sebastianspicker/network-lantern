# Orchestration helpers for Measure-NetworkThroughput (private to NetworkLantern.Throughput)

function Build-TestPlan {
  [CmdletBinding()]
  [OutputType([pscustomobject])]
  param(
    [Parameter(Mandatory)]
    [switch]$SingleTest,
    [Parameter(Mandatory)]
    [ValidateSet('TCP', 'UDP', 'Both')]
    [string]$Protocol,
    [Parameter(Mandatory)]
    [string[]]$DscpClasses,
    [Parameter(Mandatory)]
    [int[]]$TcpStreams,
    [Parameter(Mandatory)]
    [string[]]$TcpWindows,
    [Parameter(Mandatory)]
    [pscustomobject]$Caps,
    [Parameter(Mandatory)]
    [string]$UdpStart,
    [Parameter(Mandatory)]
    [string]$UdpMax,
    [Parameter(Mandatory)]
    [string]$UdpStep,
    [ValidateRange(1, 3600)]
    [int]$Duration = 10,
    [ValidateRange(0, 60)]
    [int]$Omit = 1,
    [ValidateRange(0, 1000000)]
    [int]$MaxTotalTests = 0
  )
  $nDscp = if ($SingleTest) { 1 } else { $DscpClasses.Count }
  $nTcpStreams = if ($SingleTest) { 1 } else { $TcpStreams.Count }
  $nTcpWindows = if ($SingleTest) { 1 } else { $TcpWindows.Count }
  $dirsTcp = if ($Caps.BidirSupported) { 3 } else { 2 }
  $tcpPerDscp = if ($Protocol -eq 'UDP') { 0 } else { $dirsTcp * $nTcpStreams * $nTcpWindows }
  $udpFixedPerDscp = if ($Protocol -eq 'TCP' -or $SingleTest) { 0 } else { 2 }
  try {
    $curMbps = ConvertTo-MbitPerSecond $UdpStart
    $maxMbps = ConvertTo-MbitPerSecond $UdpMax
    $requestedStepMbps = ConvertTo-MbitPerSecond $UdpStep
    $stepMbps = [math]::Max($requestedStepMbps, 1)
    $udpSatSteps = if ($Protocol -eq 'TCP' -or $SingleTest) { 0 } else { Get-Iperf3UdpSaturationStepCount -CurMbps $curMbps -MaxMbps $maxMbps -StepMbps $stepMbps }
  }
  catch {
    Write-Iperf3Error -Message $_.Exception.Message -ErrorId 'NetworkLantern.Throughput.InputValidation'
  }
  if ($requestedStepMbps -lt 1 -and $udpFixedPerDscp -gt 0) { Write-Warning "UdpStep '$UdpStep' is below 1 Mbps; using a 1 Mbps step." }
  if ($udpSatSteps -eq $script:MaxUdpSaturationIterations) {
    $highestMbps = [decimal]$curMbps + ([decimal]($udpSatSteps - 1) * [decimal]$stepMbps)
    if ($highestMbps + [decimal]$stepMbps -le [decimal]$maxMbps) {
      Write-Warning "The UDP ramp is limited to $udpSatSteps steps: the highest rate tried is $highestMbps Mbps, below UdpMax '$UdpMax'. Increase UdpStep to reach it."
    }
  }
  $udpSatPerDscp = 2 * $udpSatSteps
  $runSingleUdp = [bool]($SingleTest -and $Protocol -eq 'UDP')
  $runTcp = if ($SingleTest) { $Protocol -ne 'UDP' } else { ($Protocol -eq 'TCP' -or $Protocol -eq 'Both') }
  $runUdpMatrix = if ($SingleTest) { $false } else { ($Protocol -eq 'UDP' -or $Protocol -eq 'Both') }
  $totalApprox = if ($SingleTest) { 1 } else { $nDscp * ($tcpPerDscp + $udpFixedPerDscp + $udpSatPerDscp) }
  if ($totalApprox -lt 1) { $totalApprox = 1 }
  $withinTestBudget = ($MaxTotalTests -eq 0 -or $totalApprox -le $MaxTotalTests)
  return [pscustomobject]@{
    TotalApprox    = $totalApprox
    CurMbps        = $curMbps
    MaxMbps        = $maxMbps
    StepMbps       = $stepMbps
    DscpList       = if ($SingleTest) { $DscpClasses[0..0] } else { $DscpClasses }
    TcpStreamsList = if ($SingleTest) { @(1) } else { $TcpStreams }
    TcpWindowsList = if ($SingleTest) { @('default') } else { $TcpWindows }
    DirsTcpList    = if ($SingleTest) { @('TX') } elseif ($Caps.BidirSupported) { @('TX', 'RX', 'BD') } else { @('TX', 'RX') }
    EstimatedTestSeconds = [long]$totalApprox * [long]($Duration + $Omit)
    MaxTotalTests  = $MaxTotalTests
    WithinTestBudget = $withinTestBudget
    RunTcp         = $runTcp
    RunUdp         = $runUdpMatrix
    RunSingleUdp   = $runSingleUdp
  }
}

function Invoke-TcpMatrix {
  [CmdletBinding()]
  [OutputType([void])]
  param(
    [Parameter(Mandatory)]
    [AllowEmptyCollection()]
    [System.Collections.Generic.List[object]]$AllResultsList,
    [Parameter(Mandatory)]
    [AllowEmptyCollection()]
    [System.Collections.Generic.List[object]]$CsvRowsList,
    [Parameter(Mandatory)]
    [ref]$TestNoRef,
    [Parameter(Mandatory)]
    [string]$Dscp,
    [Parameter(Mandatory)]
    [int]$Tos,
    [Parameter(Mandatory)]
    [string]$Stack,
    [Parameter(Mandatory)]
    [string]$Target,
    [Parameter(Mandatory)]
    [int]$Port,
    [Parameter(Mandatory)]
    [int]$Duration,
    [Parameter(Mandatory)]
    [int]$Omit,
    [Parameter(Mandatory)]
    [int]$ConnectTimeoutMs,
    [Parameter(Mandatory)]
    [pscustomobject]$Caps,
    [Parameter(Mandatory)]
    [string[]]$DirsTcpList,
    [Parameter(Mandatory)]
    [int[]]$TcpStreamsList,
    [Parameter(Mandatory)]
    [string[]]$TcpWindowsList,
    [switch]$Progress,
    [Parameter(Mandatory)]
    [int]$TotalApprox
  )
  foreach ($dir in $DirsTcpList) {
    if ($dir -eq 'BD' -and -not $Caps.BidirSupported) { continue }
    foreach ($s in $TcpStreamsList) {
      foreach ($w in $TcpWindowsList) {
        $TestNoRef.Value++
        $testNo = $TestNoRef.Value
        if ($Progress) {
          $pct = [math]::Min(100, [int](100 * $testNo / $TotalApprox))
          Write-Information -InformationAction Continue "Running test $testNo/$TotalApprox ($pct%) (TCP $dir $Dscp P=$s w=$w)..."
        }
        $null = Invoke-SingleIperf3TestAndAddResult -AllResultsList $AllResultsList -CsvRowsList $CsvRowsList -No $testNo -Proto 'TCP' -Dir $dir -DSCP $Dscp -Tos $Tos -Streams $s -Window $w -UdpBw '' -Stack $Stack -Target $Target -Port $Port -Duration $Duration -Omit $Omit -ConnectTimeoutMs $ConnectTimeoutMs -Caps $Caps
      }
    }
  }
}

function Invoke-UdpMatrix {
  [CmdletBinding()]
  [OutputType([void])]
  param(
    [Parameter(Mandatory)]
    [AllowEmptyCollection()]
    [System.Collections.Generic.List[object]]$AllResultsList,
    [Parameter(Mandatory)]
    [AllowEmptyCollection()]
    [System.Collections.Generic.List[object]]$CsvRowsList,
    [Parameter(Mandatory)]
    [ref]$TestNoRef,
    [Parameter(Mandatory)]
    [string]$Dscp,
    [Parameter(Mandatory)]
    [int]$Tos,
    [Parameter(Mandatory)]
    [string]$Stack,
    [Parameter(Mandatory)]
    [string]$Target,
    [Parameter(Mandatory)]
    [int]$Port,
    [Parameter(Mandatory)]
    [int]$Duration,
    [Parameter(Mandatory)]
    [int]$Omit,
    [Parameter(Mandatory)]
    [int]$ConnectTimeoutMs,
    [Parameter(Mandatory)]
    [pscustomobject]$Caps,
    [Parameter(Mandatory)]
    [string]$UdpStart,
    [switch]$Progress,
    [Parameter(Mandatory)]
    [int]$TotalApprox
  )
  foreach ($dir in @('TX', 'RX')) {
    $TestNoRef.Value++
    $testNo = $TestNoRef.Value
    if ($Progress) {
      $pct = [math]::Min(100, [int](100 * $testNo / $TotalApprox))
      Write-Information -InformationAction Continue "Running test $testNo/$TotalApprox ($pct%) (UDP $dir $Dscp)..."
    }
    $null = Invoke-SingleIperf3TestAndAddResult -AllResultsList $AllResultsList -CsvRowsList $CsvRowsList -No $testNo -Proto 'UDP' -Dir $dir -DSCP $Dscp -Tos $Tos -Window '' -UdpBw $UdpStart -Stack $Stack -Target $Target -Port $Port -Duration $Duration -Omit $Omit -ConnectTimeoutMs $ConnectTimeoutMs -Caps $Caps
  }
}

function Invoke-UdpSingleTest {
  [CmdletBinding()]
  [OutputType([void])]
  param(
    [Parameter(Mandatory)]
    [AllowEmptyCollection()]
    [System.Collections.Generic.List[object]]$AllResultsList,
    [Parameter(Mandatory)]
    [AllowEmptyCollection()]
    [System.Collections.Generic.List[object]]$CsvRowsList,
    [Parameter(Mandatory)]
    [ref]$TestNoRef,
    [Parameter(Mandatory)]
    [string]$Dscp,
    [Parameter(Mandatory)]
    [int]$Tos,
    [Parameter(Mandatory)]
    [string]$Stack,
    [Parameter(Mandatory)]
    [string]$Target,
    [Parameter(Mandatory)]
    [int]$Port,
    [Parameter(Mandatory)]
    [int]$Duration,
    [Parameter(Mandatory)]
    [int]$Omit,
    [Parameter(Mandatory)]
    [int]$ConnectTimeoutMs,
    [Parameter(Mandatory)]
    [pscustomobject]$Caps,
    [Parameter(Mandatory)]
    [string]$UdpStart,
    [switch]$Progress,
    [Parameter(Mandatory)]
    [int]$TotalApprox
  )
  $TestNoRef.Value++
  $testNo = $TestNoRef.Value
  if ($Progress) {
    $pct = [math]::Min(100, [int](100 * $testNo / $TotalApprox))
    Write-Information -InformationAction Continue "Running test $testNo/$TotalApprox ($pct%) (UDP TX $Dscp)..."
  }
  $null = Invoke-SingleIperf3TestAndAddResult -AllResultsList $AllResultsList -CsvRowsList $CsvRowsList -No $testNo -Proto 'UDP' -Dir 'TX' -DSCP $Dscp -Tos $Tos -Window '' -UdpBw $UdpStart -Stack $Stack -Target $Target -Port $Port -Duration $Duration -Omit $Omit -ConnectTimeoutMs $ConnectTimeoutMs -Caps $Caps
}

function Invoke-UdpSaturationMatrix {
  [CmdletBinding()]
  [OutputType([void])]
  param(
    [Parameter(Mandatory)]
    [AllowEmptyCollection()]
    [System.Collections.Generic.List[object]]$AllResultsList,
    [Parameter(Mandatory)]
    [AllowEmptyCollection()]
    [System.Collections.Generic.List[object]]$CsvRowsList,
    [Parameter(Mandatory)]
    [ref]$TestNoRef,
    [Parameter(Mandatory)]
    [string]$Dscp,
    [Parameter(Mandatory)]
    [int]$Tos,
    [Parameter(Mandatory)]
    [string]$Stack,
    [Parameter(Mandatory)]
    [string]$Target,
    [Parameter(Mandatory)]
    [int]$Port,
    [Parameter(Mandatory)]
    [int]$Duration,
    [Parameter(Mandatory)]
    [int]$Omit,
    [Parameter(Mandatory)]
    [int]$ConnectTimeoutMs,
    [Parameter(Mandatory)]
    [pscustomobject]$Caps,
    [Parameter(Mandatory)]
    [double]$UdpLossThreshold,
    [Parameter(Mandatory)]
    [double]$CurMbps,
    [Parameter(Mandatory)]
    [double]$MaxMbps,
    [Parameter(Mandatory)]
    [double]$StepMbps,
    [switch]$Progress,
    [Parameter(Mandatory)]
    [int]$TotalApprox
  )
  Invoke-UdpSaturationForDscp -AllResultsList $AllResultsList -CsvRowsList $CsvRowsList -TestNoRef $TestNoRef `
    -Dscp $Dscp -Tos $Tos -Stack $Stack -Target $Target -Port $Port -Duration $Duration -Omit $Omit -ConnectTimeoutMs $ConnectTimeoutMs -Caps $Caps `
    -UdpLossThreshold $UdpLossThreshold -CurMbps $CurMbps -MaxMbps $MaxMbps -StepMbps $StepMbps -Progress:$Progress -TotalApprox $TotalApprox
}

function Write-FinalOutputs {
  [CmdletBinding()]
  [OutputType([pscustomobject])]
  param(
    [Parameter(Mandatory)]
    [AllowEmptyCollection()]
    [System.Collections.Generic.List[object]]$CsvRowsList,
    [Parameter(Mandatory)]
    [AllowEmptyCollection()]
    [System.Collections.Generic.List[object]]$AllResultsList,
    [Parameter(Mandatory)]
    [string]$CsvPath,
    [Parameter(Mandatory)]
    [string]$JsonPath,
    [Parameter(Mandatory)]
    [pscustomobject]$FinalResultObject,
    [Parameter(Mandatory)]
    [string]$OutDir,
    [Parameter(Mandatory)]
    [string]$Timestamp,
    [string]$StartedUtc,
    [string]$CompletedUtc,
    [double]$ElapsedSeconds = 0,
    [string]$Iperf3Version,
    [nullable[double]]$ThresholdMinThroughputMbps,
    [nullable[double]]$ThresholdMaxLossPct,
    [nullable[double]]$ThresholdMaxJitterMs,
    [string]$Interruption
  )
  try {
    $csvText = (($CsvRowsList | ConvertTo-Csv -NoTypeInformation) -join [Environment]::NewLine) + [Environment]::NewLine
    Set-Iperf3TextFileAtomic -Path $CsvPath -Text $csvText
    $csvStatus = 'OK'
  }
  catch {
    Write-Warning "Failed to write CSV output to '$CsvPath': $($_.Exception.Message)"
    $CsvPath = $null
    $csvStatus = 'Warn'
  }
  try {
    Set-Iperf3JsonFileAtomic -Path $JsonPath -InputObject $FinalResultObject
    $jsonStatus = 'OK'
  }
  catch {
    Write-Warning "Failed to write JSON output to '$JsonPath': $($_.Exception.Message)"
    $JsonPath = $null
    $jsonStatus = 'Warn'
  }
  $failedCount = @($AllResultsList | Where-Object {
      $_.ExitCode -ne 0 -or
      $_.JsonParseError -or
      ($_.PSObject.Properties.Name -contains 'MetricError' -and $_.MetricError)
    }).Count
  $parseErrorCount = @($AllResultsList | Where-Object { $_.JsonParseError }).Count
  $runSummary = Build-RunSummary -Results $AllResultsList.ToArray() -TestCount $AllResultsList.Count -ParseErrorCount $parseErrorCount -Target $FinalResultObject.Target -Port $FinalResultObject.Port -Stack $FinalResultObject.Stack -Timestamp $Timestamp -OutDir $OutDir -StartedUtc $StartedUtc -CompletedUtc $CompletedUtc -ElapsedSeconds $ElapsedSeconds -Iperf3Version $Iperf3Version -ThresholdMinThroughputMbps $ThresholdMinThroughputMbps -ThresholdMaxLossPct $ThresholdMaxLossPct -ThresholdMaxJitterMs $ThresholdMaxJitterMs -Interruption $Interruption
  $runSummary.ArtifactStatus.Csv = $csvStatus
  $runSummary.ArtifactStatus.Json = $jsonStatus
  # Lost measurements are no clean success, even if every test passed.
  if ($runSummary.Status -eq 'Success' -and 'Warn' -in @($csvStatus, $jsonStatus)) {
    $runSummary.Status = 'PartialFailure'
    $runSummary.ExitCode = $script:ExitCodes.PartialFailure
  }
  # Create the human-readable report first, but persist the summary JSON only
  # after every artifact status and supplemental path is final.
  $supplemental = Write-Iperf3SupplementalReports -RunSummary $runSummary -OutDir $OutDir -Timestamp $Timestamp -DeferSummaryJson
  $summaryWritePath = Join-Path -Path $OutDir -ChildPath "iperf3_summary_$Timestamp.json"
  $summaryJsonPath = $null
  $runSummary.ArtifactStatus.ReportMd = $supplemental.ReportMdStatus
  $runSummary.Supplemental.SummaryJsonPath = $null
  $runSummary.Supplemental.ReportMdPath = $supplemental.ReportMdPath
  # The report and run index deliberately omit the summary path until that leaf
  # exists. This prevents durable references to a summary whose final write fails.
  $runIndexPath = Write-Iperf3RunIndex -OutDir $OutDir -RunSummary $runSummary -CsvPath $CsvPath -JsonPath $JsonPath -SummaryJsonPath $null -ReportMdPath $supplemental.ReportMdPath
  $runSummary.ArtifactStatus.RunIndex = if ($runIndexPath) { 'OK' } else { 'Warn' }
  $runSummary.Supplemental.RunIndexPath = $runIndexPath
  # The atomic write below is the final operation. Mark its intended success in
  # the serialized object, then downgrade the in-memory result if the write fails.
  $runSummary.ArtifactStatus.SummaryJson = 'OK'
  $artifactStatuses = @(
    $runSummary.ArtifactStatus.Csv,
    $runSummary.ArtifactStatus.Json,
    $runSummary.ArtifactStatus.SummaryJson,
    $runSummary.ArtifactStatus.ReportMd,
    $runSummary.ArtifactStatus.RunIndex
  )
  $runSummary.ArtifactStatus.Complete = -not ($artifactStatuses -contains 'Warn')
  try {
    $summaryJsonPath = $summaryWritePath
    $runSummary.Supplemental.SummaryJsonPath = $summaryJsonPath
    Set-Iperf3JsonFileAtomic -Path $summaryWritePath -InputObject $runSummary
  }
  catch {
    Write-Warning "Failed to write summary JSON: $_"
    $summaryJsonPath = $null
    $runSummary.ArtifactStatus.SummaryJson = 'Warn'
    $runSummary.ArtifactStatus.Complete = $false
    $runSummary.Supplemental.SummaryJsonPath = $null
  }
  return [pscustomobject]@{
    FailedCount      = $failedCount
    ParseErrorCount  = $parseErrorCount
    RunSummary       = $runSummary
    SummaryJsonPath  = $summaryJsonPath
    ReportMdPath     = $supplemental.ReportMdPath
    RunIndexPath     = $runIndexPath
  }
}
