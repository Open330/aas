# Runs install.ps1 with a stand-in for aas.exe and checks what it does to the user PATH, and that
# it can replace an aas that is running.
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
$names = "AAS_DOWNLOAD_BASE", "AAS_SKIP_ATTESTATION", "AAS_BIN_DIR", "AAS_CONFIG_DIR", "AAS_PATH_TEST"
$variables = @{}
foreach ($name in $names) { $variables[$name] = [Environment]::GetEnvironmentVariable($name) }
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

  # Longer than any limit that Windows or .NET has for a variable.
  $long = (1..1500 | ForEach-Object { "%USERPROFILE%\a-long-folder-name\$_" }) -join ";"

  $cases = @(
    @("adds its folder and keeps variables", "ExpandString|%USERPROFILE%\bin;C:\tools", "ExpandString|%USERPROFILE%\bin;C:\tools;$bin"),
    @("does not add it twice", "ExpandString|%USERPROFILE%\bin;$bin", "ExpandString|%USERPROFILE%\bin;$bin"),
    @("finds it behind a variable", "ExpandString|%AAS_PATH_TEST%\bin\;C:\tools", "ExpandString|%AAS_PATH_TEST%\bin\;C:\tools"),
    @("keeps the type of a plain value", "String|C:\tools", "String|C:\tools;$bin"),
    @("finds it in another case", "String|$($bin.ToUpper())\;C:\tools", "String|$($bin.ToUpper())\;C:\tools"),
    @("does not count a variable in a plain value", "String|%AAS_PATH_TEST%\bin", "String|%AAS_PATH_TEST%\bin;$bin"),
    @("keeps a long PATH whole", "ExpandString|$long", "ExpandString|$long;$bin"),
    @("fills an empty PATH", "ExpandString|", "ExpandString|$bin"),
    @("fills an empty plain PATH", "String|", "String|$bin"),
    @("fills a PATH of separators", "ExpandString|;;", "ExpandString|$bin"),
    @("creates a missing PATH", "(none)", "ExpandString|$bin")
  )
  foreach ($case in $cases) {
    $name, $start, $want = $case
    Set-StoredPath $start
    & $Installer *> $null
    $got = Get-StoredPath
    if ($got -ceq $want) { "ok   $name" } else { $failed++; "FAIL $name`n     want $want`n     got  $got" }
  }

  # A running aas: the stand-in waits for an answer that this listener never gives.
  $installed = Join-Path $bin "aas.exe"
  $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
  $listener.Start()
  $running = Start-Process $installed "http://127.0.0.1:$($listener.LocalEndpoint.Port)/" -PassThru -WindowStyle Hidden
  while (-not $listener.Pending()) {
    if ($running.HasExited) { throw "the stand-in for a running aas has stopped" }
    Start-Sleep -Milliseconds 100
  }
  Set-StoredPath "String|C:\tools"
  $said = try { & $Installer *>&1 | Out-String } catch { "ended with: $_" }
  $old = @(Get-ChildItem $bin -Force -Filter ".aas.*.backup.exe").Count
  $got = "running=$(-not $running.HasExited) old=$old said=$($said -match 'still running') path=$(Get-StoredPath)"
  $want = "running=True old=1 said=True path=String|C:\tools;$bin"
  $name = "replaces an aas that is running"
  if ($got -ceq $want) { "ok   $name" } else { $failed++; "FAIL $name`n     want $want`n     got  $got`n     $said" }

  $running.Kill()
  $running.WaitForExit()
  $running = $null
  $said = try { & $Installer *>&1 | Out-String } catch { "ended with: $_" }
  $got = "files=$(@(Get-ChildItem $bin -Force).Name -join ',') said=$($said -match 'still running|ended with')"
  $want = "files=aas.exe said=False"
  $name = "removes the old one once it has stopped"
  if ($got -ceq $want) { "ok   $name" } else { $failed++; "FAIL $name`n     want $want`n     got  $got`n     $said" }
} finally {
  if ($running) { $running.Kill(); $running.WaitForExit() }
  if ($listener) { $listener.Stop() }
  Set-StoredPath $before
  # Tells Windows that the PATH is back, as the installer told it about the change.
  [Environment]::SetEnvironmentVariable("AAS_INSTALL_PATH_CHANGED", $null, "User")
  foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $variables[$name]) }
  Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
if ((Get-StoredPath) -cne $before) { throw "the user PATH was not put back" }
if ($failed) { throw "$failed failed" }
