# aas installer for Windows — downloads the prebuilt binary from GitHub Releases.
#
#   irm https://raw.githubusercontent.com/open330/aas/main/install.ps1 | iex
#
# Env overrides:
#   $env:AAS_VERSION = "v0.2.15"           # pin a version (default: latest)
#   $env:AAS_BIN_DIR = "$HOME\bin"        # install location
#   $env:AAS_SKIP_ATTESTATION = "1"         # skip provenance verification (not recommended)
#   $env:AAS_DOWNLOAD_BASE = "https://..."  # release-asset base URL (testing/mirror use)

$ErrorActionPreference = "Stop"
$repo = "open330/aas"
$signerWorkflow = "Open330/aas/.github/workflows/release.yml"
$bin = "aas"
$target = "x86_64-pc-windows-msvc"
$asset = "$bin-$target.zip"
$checksumAsset = "$bin-$target.sha256"

$version = if ($env:AAS_VERSION) { $env:AAS_VERSION } else { "latest" }
$url = if ($env:AAS_DOWNLOAD_BASE) {
  $env:AAS_DOWNLOAD_BASE.TrimEnd('/') + "/$asset"
} elseif ($version -eq "latest") {
  "https://github.com/$repo/releases/latest/download/$asset"
} else {
  "https://github.com/$repo/releases/download/$version/$asset"
}
$checksumUrl = if ($env:AAS_DOWNLOAD_BASE) {
  $env:AAS_DOWNLOAD_BASE.TrimEnd('/') + "/$checksumAsset"
} elseif ($version -eq "latest") {
  "https://github.com/$repo/releases/latest/download/$checksumAsset"
} else {
  "https://github.com/$repo/releases/download/$version/$checksumAsset"
}

# What happened, the safest way on, and what the other way gives up, together on one screen.
function Write-Unverified([string]$reason, [string]$how, [string[]]$commands) {
  $installer = "irm https://raw.githubusercontent.com/open330/aas/main/install.ps1 | iex"
  $lines = @(
    "", "aas was not installed or changed: $reason",
    "The download is intact, but whether it really comes from the aas project was not checked.",
    "", "Safest: let GitHub's signature prove it. $how"
  )
  $lines += (@($commands) + $installer) | ForEach-Object { "    $_" }
  $lines += @(
    "", "To install without that proof (less safe): only an incomplete or damaged download would be",
    "noticed, not a release that someone else had replaced.",
    "    `$env:AAS_SKIP_ATTESTATION = '1'; try { $installer } finally { `$env:AAS_SKIP_ATTESTATION = `$null }", ""
  )
  if ("$env:AAS_VERSION$env:AAS_BIN_DIR$env:AAS_DOWNLOAD_BASE") {
    $lines += "In a new window, set AAS_VERSION, AAS_BIN_DIR and AAS_DOWNLOAD_BASE again if you used them.", ""
  }
  $lines | ForEach-Object { Write-Host $_ }
}

$binDir = if ($env:AAS_BIN_DIR) { $env:AAS_BIN_DIR } else { "$env:LOCALAPPDATA\Programs\aas" }
New-Item -ItemType Directory -Force -Path $binDir | Out-Null

$tmp = New-Item -ItemType Directory -Force -Path (Join-Path $env:TEMP ("aas-" + [guid]::NewGuid()))
$originalStateDir = $env:AAS_CONFIG_DIR
try {
  Write-Host "Downloading $asset ..."
  $zip = Join-Path $tmp $asset
  $checksum = Join-Path $tmp $checksumAsset
  Invoke-WebRequest -Uri $url -OutFile $zip -UseBasicParsing
  Invoke-WebRequest -Uri $checksumUrl -OutFile $checksum -UseBasicParsing
  $expected = ((Get-Content -Raw $checksum).Trim() -split '\s+')[0].ToLowerInvariant()
  if ($expected -notmatch '^[0-9a-f]{64}$') { throw "invalid checksum file: $checksumAsset" }
  $actual = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLowerInvariant()
  if ($actual -ne $expected) { throw "checksum verification failed for $asset" }

  if ($env:AAS_SKIP_ATTESTATION -ne "1") {
    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
      if (Get-Command winget -ErrorAction SilentlyContinue) {
        Write-Unverified "the GitHub CLI (gh) is missing." "Install gh, sign in, then run this again:" @("winget install --id GitHub.cli", "# then, in a new PowerShell window:", "gh auth login")
      } else {
        Write-Unverified "the GitHub CLI (gh) is missing." "Install gh from https://cli.github.com, open a new PowerShell window, sign in, then run this again:" @("gh auth login")
      }
      throw "aas was not installed: the GitHub CLI (gh) is missing"
    }
    # cmd joins the output: Windows PowerShell can turn redirected stderr into an error.
    if ((& cmd /c "gh attestation --help 2>&1" | Out-String).Contains("unknown command")) {
      Write-Unverified "this GitHub CLI (gh) is too old to check it." "Update gh from https://cli.github.com, sign in, then run this again:" @("gh auth login")
      throw "aas was not installed: the GitHub CLI (gh) is too old"
    }
    & gh attestation verify $zip `
      --repo $repo `
      --signer-workflow $signerWorkflow `
      --deny-self-hosted-runners | Out-Null
    # gh returns 4 only when it has no login. `gh auth status` also fails without a network.
    if ($LASTEXITCODE -eq 4) {
      Write-Unverified "the GitHub CLI (gh) is not signed in." "Sign in, then run this again:" @("gh auth login")
      throw "aas was not installed: the GitHub CLI (gh) is not signed in"
    }
    # This may be a release that is not ours: do not offer to skip the check.
    if ($LASTEXITCODE -ne 0) {
      throw "aas was not installed or changed: GitHub's signature for this release could not be confirmed. If gh says `"Bad credentials`" above, run: gh auth login. Otherwise try again later; if it keeps failing, report it at https://github.com/$repo/issues"
    }
  }

  Expand-Archive -Path $zip -DestinationPath $tmp -Force
  $exe = Get-ChildItem -Path $tmp -Recurse -Filter "$bin.exe" | Select-Object -First 1
  if (-not $exe) { throw "binary '$bin.exe' not found in archive" }

  # New Windows credential files inherit the permissions of the AAS state directory.
  # Set the ACL while the directory is empty. Leave an existing store to its owner.
  $stateBase = [Environment]::GetFolderPath([Environment+SpecialFolder]::ApplicationData)
  $stateDir = Join-Path $stateBase "aas"
  $legacyDir = Join-Path $stateBase "asx"
  if (-not $env:AAS_CONFIG_DIR -and -not (Test-Path -LiteralPath $stateDir) -and
      -not (Test-Path -LiteralPath $legacyDir)) {
    $userSid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetSecurityDescriptorSddlForm("D:P(A;OICI;FA;;;${userSid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
    if ($PSVersionTable.PSEdition -eq "Desktop") {
      [IO.Directory]::CreateDirectory($stateDir, $acl) | Out-Null
    } else {
      [IO.FileSystemAclExtensions]::CreateDirectory($acl, $stateDir) | Out-Null
    }
  }

  # Version checks should not migrate or access the user's state.
  $env:AAS_CONFIG_DIR = Join-Path $tmp "version-check-state"
  $destination = Join-Path $binDir "$bin.exe"
  $stage = Join-Path $binDir (".$bin." + [guid]::NewGuid() + ".tmp.exe")
  Copy-Item $exe.FullName $stage
  & $stage --version
  if ($LASTEXITCODE -ne 0) { throw "downloaded binary failed its execution check" }
  if (Test-Path $destination) {
    $backup = Join-Path $binDir (".$bin." + [guid]::NewGuid() + ".backup.exe")
    [System.IO.File]::Replace($stage, $destination, $backup, $true)
    # Windows does not delete a program that is running. Leave it, and remove it with any left
    # by an earlier install the next time.
    Get-ChildItem -LiteralPath $binDir -Force -Filter ".$bin.*.backup.exe" |
      Remove-Item -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $backup) {
      Write-Host "An older $bin is still running. It keeps its version until it is started again."
    }
  } else {
    [System.IO.File]::Move($stage, $destination)
  }
  Write-Host "Installed $bin -> $binDir\$bin.exe"

  # Read and write the value as it is stored: [Environment] would replace entries such as
  # %USERPROFILE%\bin with what they mean now, and store the value as one that cannot use them.
  $environment = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
  $userPath = [string]$environment.GetValue("Path", "", "DoNotExpandEnvironmentNames")
  $pathKind = if ($environment.GetValueNames() -contains "Path") {
    $environment.GetValueKind("Path")
  } else {
    [Microsoft.Win32.RegistryValueKind]::ExpandString
  }
  $separator = [IO.Path]::PathSeparator
  $normalizedBinDir = [IO.Path]::GetFullPath($binDir).TrimEnd(
    [IO.Path]::DirectorySeparatorChar,
    [IO.Path]::AltDirectorySeparatorChar
  )
  $pathEntries = @($userPath -split [Regex]::Escape([string]$separator) | Where-Object { $_ })
  $alreadyPresent = $false
  foreach ($entry in $pathEntries) {
    try {
      # Windows replaces variables only in a value of this type.
      $folder = if ($pathKind -eq [Microsoft.Win32.RegistryValueKind]::ExpandString) {
        [Environment]::ExpandEnvironmentVariables($entry)
      } else {
        $entry
      }
      $normalizedEntry = [IO.Path]::GetFullPath($folder).TrimEnd(
        [IO.Path]::DirectorySeparatorChar,
        [IO.Path]::AltDirectorySeparatorChar
      )
      if ([string]::Equals($normalizedEntry, $normalizedBinDir, [StringComparison]::OrdinalIgnoreCase)) {
        $alreadyPresent = $true
        break
      }
    } catch {
      # Preserve malformed legacy entries, but never treat a substring/wildcard match as equal.
    }
  }
  if (-not $alreadyPresent) {
    $newUserPath = (@($pathEntries) + $binDir) -join $separator
    $environment.SetValue("Path", $newUserPath, $pathKind)
    # Removing a variable that does not exist tells Windows that the environment changed.
    [Environment]::SetEnvironmentVariable("AAS_INSTALL_PATH_CHANGED", $null, "User")
    Write-Host "Added $binDir to your user PATH (restart your shell)."
  }
  & $destination --version
  if ($LASTEXITCODE -ne 0) { throw "installed binary failed its execution check" }
} finally {
  $env:AAS_CONFIG_DIR = $originalStateDir
  if ($stage -and (Test-Path $stage)) { Remove-Item $stage -Force -ErrorAction SilentlyContinue }
  Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
