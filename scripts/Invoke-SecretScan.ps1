<#
.SYNOPSIS
Lightweight secret scan over the repository (no output of matches).

.DESCRIPTION
Scans tracked files and untracked files that are not ignored by Git for common
secret patterns. Use in CI and locally; exits with 1 if any pattern is found.
#>
[CmdletBinding()]
param(
  [string]$Path = (Join-Path (Split-Path -Parent $PSScriptRoot) '.')
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$patterns = @(
  '-----BEGIN ([A-Z0-9]+ )*PRIVATE KEY( BLOCK)?-----',
  'AKIA[0-9A-Z]{16}',
  'ASIA[0-9A-Z]{16}',
  'ghp_[A-Za-z0-9]{36}',
  'gho_[A-Za-z0-9]{36}',
  'ghu_[A-Za-z0-9]{36}',
  'ghs_[A-Za-z0-9]{36}',
  'ghr_[A-Za-z0-9]{36}',
  'github_pat_[A-Za-z0-9_]{22,}',
  'xox[baprs]-[A-Za-z0-9-]{10,48}',
  'sk-[A-Za-z0-9]{20,}',
  'sk-(ant|proj)-[A-Za-z0-9_-]{20,}',
  'AIza[A-Za-z0-9_\\-]{35}',
  'eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}',
  'npm_[A-Za-z0-9]{36}',
  'pypi-[A-Za-z0-9]{60,}',
  'SG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}',
  'sk_live_[A-Za-z0-9]{24,}',
  'rk_live_[A-Za-z0-9]{24,}'
)

$hitCount = 0
$selfName = [System.IO.Path]::GetFileName($MyInvocation.MyCommand.Path)
$binaryExts = @('.exe','.dll','.zip','.gz','.tar','.png','.jpg','.gif','.ico','.woff','.woff2','.ttf','.eot','.pdf')
$root = (Resolve-Path -LiteralPath $Path -ErrorAction Stop).Path
$git = Get-Command -Name git -ErrorAction SilentlyContinue

if ((Test-Path -LiteralPath (Join-Path $root '.git')) -and $git) {
  # Git quotes names with non-ASCII characters by default and always writes UTF-8.
  $gitArguments = @('-C', $root, '-c', 'core.quotepath=off', 'ls-files')
  $consoleEncoding = [Console]::OutputEncoding
  try {
    [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
    $relativeFiles = @(& $git.Source @gitArguments --cached --others --exclude-standard)
    $listed = $LASTEXITCODE -eq 0
    $deletedFiles = @(& $git.Source @gitArguments --deleted)
    $listed = $listed -and $LASTEXITCODE -eq 0
  } finally {
    [Console]::OutputEncoding = $consoleEncoding
  }
  if (-not $listed) {
    throw 'Could not enumerate Git publication candidates for secret scanning.'
  }
  $files = @(
    foreach ($relativeFile in $relativeFiles) {
      $fullPath = Join-Path -Path $root -ChildPath $relativeFile
      if (Test-Path -LiteralPath $fullPath -PathType Leaf) {
        Get-Item -LiteralPath $fullPath -Force -ErrorAction Stop
      } elseif ($deletedFiles -cnotcontains $relativeFile -and -not (Test-Path -LiteralPath $fullPath)) {
        throw "The secret scan could not find a file that Git lists: $relativeFile"
      }
    }
  )
} else {
  $files = @(Get-ChildItem -LiteralPath $root -Recurse -File -Force -ErrorAction SilentlyContinue |
      Where-Object {
        $parts = $_.FullName.Split([IO.Path]::DirectorySeparatorChar)
        $parts -notcontains '.git' -and
          $parts -notcontains '.cache' -and
          $parts -notcontains 'artifacts'
      })
}

$files = @(
  $files | Where-Object {
    $_.Name -ne $selfName -and $_.Extension -notin $binaryExts
  }
)

$matchers = @($patterns | ForEach-Object {
    [regex]::new($_, [System.Text.RegularExpressions.RegexOptions]::IgnoreCase)
  })
$candidatePattern = [regex]::new(($patterns -join '|'), [System.Text.RegularExpressions.RegexOptions]::IgnoreCase)
foreach ($file in $files) {
  # ReadLines uses UTF-8 with BOM detection, as Select-String does by default.
  # Count once per matching pattern per line, including overlapping patterns.
  foreach ($line in [System.IO.File]::ReadLines($file.FullName)) {
    if (-not $candidatePattern.IsMatch($line)) { continue }
    foreach ($matcher in $matchers) {
      if ($matcher.IsMatch($line)) { $hitCount++ }
    }
  }
}

if ($hitCount -gt 0) {
  Write-Error "Potential secrets detected ($hitCount). Review locally; output suppressed."
  exit 1
}
Write-Verbose "Secret scan: no matches."
