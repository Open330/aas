# Runs install.ps1 where the publisher cannot be checked and looks at what it tells the user.
param([string]$Installer = (Join-Path $PSScriptRoot "..\install.ps1"))

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$work = Join-Path $env:TEMP ("aas-guidance-" + [guid]::NewGuid())
$names = "AAS_DOWNLOAD_BASE", "AAS_SKIP_ATTESTATION", "AAS_BIN_DIR", "AAS_CONFIG_DIR", "PATH"
$variables = @{}
foreach ($name in $names) { $variables[$name] = [Environment]::GetEnvironmentVariable($name) }

# The installer calls this one: PowerShell 7 cannot download from a file address.
function Invoke-WebRequest([Uri]$Uri, [string]$OutFile, [switch]$UseBasicParsing) {
  Copy-Item -LiteralPath $Uri.LocalPath $OutFile
}

$failed = 0
try {
  foreach ($name in "files", "winget", "unsigned", "refused") {
    New-Item -ItemType Directory -Path (Join-Path $work $name) | Out-Null
  }
  Set-Content (Join-Path $work "winget\winget.cmd") "@exit /b 0"
  Set-Content (Join-Path $work "unsigned\gh.cmd") "@exit /b 1"
  Set-Content (Join-Path $work "refused\gh.cmd") "@if `"%1`"==`"auth`" (exit /b 0) else (exit /b 1)"
  # The check comes before the archive is opened, so anything will do.
  $zip = Join-Path $work "files\aas-x86_64-pc-windows-msvc.zip"
  Set-Content $zip "not opened"
  (Get-FileHash $zip).Hash | Set-Content (Join-Path $work "files\aas-x86_64-pc-windows-msvc.sha256")
  $env:AAS_DOWNLOAD_BASE = ([Uri](Join-Path $work "files")).AbsoluteUri
  $env:AAS_SKIP_ATTESTATION = $null
  $env:AAS_BIN_DIR = Join-Path $work "bin"
  $env:AAS_CONFIG_DIR = Join-Path $work "state"

  $cases = @(
    @("without gh", "none", $true, "Install gh from https://cli.github.com"),
    @("without gh, with winget", "winget", $true, "    winget install --id GitHub.cli"),
    @("gh is not signed in", "unsigned", $true, "aas was not installed: the GitHub CLI (gh) is not signed in."),
    @("the signature is refused", "refused", $false, "could not be confirmed")
  )
  foreach ($case in $cases) {
    $name, $folder, $skip, $want = $case
    $env:PATH = (Join-Path $work $folder) + ";$env:SystemRoot\System32"
    $output = & { try { & $Installer } catch { "stopped: $_" } } 6>&1 | Out-String -Width 500
    $offers = $output.Contains("`$env:AAS_SKIP_ATTESTATION = '1'; irm")
    if ($output.Contains("stopped: aas was not installed") -and $output.Contains($want) -and $offers -eq $skip -and
        -not (Test-Path (Join-Path $work "bin\aas.exe"))) {
      "ok   $name"
    } else {
      $failed++
      "FAIL $name`n$output"
    }
  }
} finally {
  foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $variables[$name]) }
  Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
if ($failed) { throw "$failed failed" }
