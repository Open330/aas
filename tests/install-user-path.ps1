# Runs install.ps1 with a stand-in for aas.exe and checks what it does to the user PATH.
# It changes the PATH of the user who runs it and puts it back at the end.
param([string]$Installer = (Join-Path $PSScriptRoot "..\install.ps1"))

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$work = Join-Path $env:TEMP ("aas-path-" + [guid]::NewGuid())
$bin = Join-Path $work "bin"
$key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")

function Get-StoredPath {
  if ($key.GetValueNames() -notcontains "Path") { return "(none)" }
  "$($key.GetValueKind('Path'))|$($key.GetValue('Path', $null, 'DoNotExpandEnvironmentNames'))"
}
function Set-StoredPath([string]$stored) {
  if ($stored -eq "(none)") { $key.DeleteValue("Path", $false); return }
  $kind, $value = $stored -split '\|', 2
  $key.SetValue("Path", $value, $kind)
}

# The installer calls this one: PowerShell 7 cannot download from a file address.
function Invoke-WebRequest([Uri]$Uri, [string]$OutFile, [switch]$UseBasicParsing) {
  Copy-Item -LiteralPath $Uri.LocalPath $OutFile
}

$before = Get-StoredPath
$failed = 0
try {
  New-Item -ItemType Directory -Path $work, (Join-Path $work "files") | Out-Null
  Copy-Item "$env:SystemRoot\System32\curl.exe" (Join-Path $work "aas.exe")
  $zip = Join-Path $work "files\aas-x86_64-pc-windows-msvc.zip"
  Compress-Archive (Join-Path $work "aas.exe") $zip
  (Get-FileHash $zip).Hash | Set-Content (Join-Path $work "files\aas-x86_64-pc-windows-msvc.sha256")
  $env:AAS_DOWNLOAD_BASE = ([Uri](Join-Path $work "files")).AbsoluteUri
  $env:AAS_SKIP_ATTESTATION = "1"
  $env:AAS_BIN_DIR = $bin
  $env:AAS_CONFIG_DIR = Join-Path $work "state"
  $env:AAS_PATH_TEST = $work

  $cases = @(
    @("adds its folder and keeps variables", "ExpandString|%USERPROFILE%\bin;C:\tools", "ExpandString|%USERPROFILE%\bin;C:\tools;$bin"),
    @("does not add it twice", "ExpandString|%USERPROFILE%\bin;$bin", "ExpandString|%USERPROFILE%\bin;$bin"),
    @("finds it behind a variable", "ExpandString|%AAS_PATH_TEST%\bin\;C:\tools", "ExpandString|%AAS_PATH_TEST%\bin\;C:\tools"),
    @("keeps the type of a plain value", "String|C:\tools", "String|C:\tools;$bin"),
    @("creates a missing PATH", "(none)", "ExpandString|$bin")
  )
  foreach ($case in $cases) {
    $name, $start, $want = $case
    Set-StoredPath $start
    & $Installer *> $null
    $got = Get-StoredPath
    if ($got -ceq $want) { "ok   $name" } else { $failed++; "FAIL $name`n     want $want`n     got  $got" }
  }
} finally {
  Set-StoredPath $before
  Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
if ((Get-StoredPath) -cne $before) { throw "the user PATH was not put back" }
if ($failed) { throw "$failed failed" }
