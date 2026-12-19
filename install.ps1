param(
  [string]$Version = "latest",
  [string]$Dir = (Join-Path $HOME ".omp\agent\agyrs-omp\plugin"),
  [switch]$NoLink,
  [switch]$Uninstall
)

$ErrorActionPreference = "Stop"
$Repo = "ve3dy/agyRS-omp"
$Asset = "agyrs-omp-windows-x64.exe"

function Write-Log([string]$Msg) {
  Write-Host "[agyrs-omp] $Msg"
}

function Assert-Sha256([hashtable]$ExpectedSums, [bool]$RequireSums, [string]$Path, [string]$AssetName) {
  if (-not $RequireSums) { return }
  if (-not $ExpectedSums.ContainsKey($AssetName)) {
    throw "SHA256SUMS.txt is missing a checksum entry for $AssetName"
  }
  $Actual = (Get-FileHash -Path $Path -Algorithm SHA256).Hash.ToLowerInvariant()
  if ($Actual -ne $ExpectedSums[$AssetName]) {
    throw "SHA-256 mismatch for ${AssetName}: expected $($ExpectedSums[$AssetName]), got $Actual"
  }
}

function Assert-ValidPluginFilename([string]$FileName) {
  if ([string]::IsNullOrWhiteSpace($FileName) -or
      $FileName.StartsWith(".") -or
      $FileName.Contains("..") -or
      $FileName.EndsWith(".test.js") -or
      $FileName -notmatch '^[a-zA-Z0-9._-]+\.js$') {
    throw "Invalid plugin filename in manifest: $FileName"
  }
}

if ($Uninstall) {
  if (Get-Command omp -ErrorAction SilentlyContinue) {
    try { omp plugin uninstall agyrs-omp | Out-Null } catch {}
  }
  if (Test-Path $Dir) {
    Remove-Item -Recurse -Force $Dir
    Write-Log "Removed $Dir"
  }
  Write-Log "Uninstalled agyRS-omp."
  exit 0
}

$ApiUrl = if ($Version -eq "latest") {
  "https://api.github.com/repos/$Repo/releases/latest"
} else {
  "https://api.github.com/repos/$Repo/releases/tags/$Version"
}

Write-Log "Fetching release metadata from $ApiUrl..."
$Release = Invoke-RestMethod -Uri $ApiUrl -Headers @{ Accept = "application/vnd.github+json"; "User-Agent" = "agyrs-omp-installer" }
$Tag = $Release.tag_name

$BinAsset = $Release.assets | Where-Object { $_.name -eq $Asset } | Select-Object -First 1
if (-not $BinAsset) {
  throw "Release $Tag does not contain $Asset. Install from source with git + cargo."
}

$ManifestAsset = $Release.assets | Where-Object { $_.name -eq "plugin-manifest.json" } | Select-Object -First 1
$PkgAsset = $Release.assets | Where-Object { $_.name -eq "package.json" } | Select-Object -First 1
$SumsAsset = $Release.assets | Where-Object { $_.name -eq "SHA256SUMS.txt" } | Select-Object -First 1

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("agyrs-omp-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir | Out-Null

try {
  $TmpBin = Join-Path $TmpDir $Asset
  $TmpPkg = Join-Path $TmpDir "package.json"

  Write-Log "Downloading agyRS-omp $Tag ($Asset)..."
  Invoke-WebRequest -Uri $BinAsset.browser_download_url -OutFile $TmpBin

  $ExpectedSums = @{}
  $RequireSums = [bool]$SumsAsset
  if ($SumsAsset) {
    $TmpSums = Join-Path $TmpDir "SHA256SUMS.txt"
    Invoke-WebRequest -Uri $SumsAsset.browser_download_url -OutFile $TmpSums
    foreach ($Line in (Get-Content $TmpSums)) {
      if ($Line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+)$') {
        $NameKey = $Matches[2].Trim() -replace '^\./', ''
        $ExpectedSums[$NameKey] = $Matches[1].ToLowerInvariant()
      }
    }
  }

  Assert-Sha256 $ExpectedSums $RequireSums $TmpBin $Asset

  if ($PkgAsset) {
    Invoke-WebRequest -Uri $PkgAsset.browser_download_url -OutFile $TmpPkg
    Assert-Sha256 $ExpectedSums $RequireSums $TmpPkg "package.json"
  } else {
    if ([string]::IsNullOrWhiteSpace($Tag)) {
      throw "Release metadata is missing tag_name and package.json asset."
    }
    Invoke-WebRequest -Uri "https://raw.githubusercontent.com/$Repo/$Tag/package.json" -OutFile $TmpPkg
  }

  $PluginFiles = @()
  if ($ManifestAsset) {
    $TmpManifest = Join-Path $TmpDir "plugin-manifest.json"
    Invoke-WebRequest -Uri $ManifestAsset.browser_download_url -OutFile $TmpManifest
    Assert-Sha256 $ExpectedSums $RequireSums $TmpManifest "plugin-manifest.json"
    $ParsedManifest = Get-Content -Raw $TmpManifest | ConvertFrom-Json
    if (-not $ParsedManifest.files -or $ParsedManifest.files.Count -eq 0) {
      throw "plugin-manifest.json is malformed or lists no plugin files."
    }
    $PluginFiles = @($ParsedManifest.files | ForEach-Object { [string]$_ } | Select-Object -Unique)
  } else {
    $ParsedPkg = Get-Content -Raw $TmpPkg | ConvertFrom-Json
    if ($ParsedPkg.files) {
      $PluginFiles = @(
        $ParsedPkg.files |
          ForEach-Object { ([string]$_) -replace '^\./', '' } |
          Where-Object { $_ -like 'plugin/*.js' -and $_ -notlike '*.test.js' } |
          ForEach-Object { $_.Substring(7) } |
          Select-Object -Unique
      )
    }
    if ($PluginFiles.Count -eq 0) {
      $PluginFiles = @("index.js")
    }
  }

  if (-not ($PluginFiles -contains "index.js")) {
    throw "Plugin manifest must include index.js."
  }

  foreach ($FileName in $PluginFiles) {
    Assert-ValidPluginFilename $FileName
    $AssetName = "plugin-$FileName"
    $TmpPluginFile = Join-Path $TmpDir $AssetName
    $PluginAsset = $Release.assets | Where-Object { $_.name -eq $AssetName } | Select-Object -First 1
    if ($PluginAsset) {
      Invoke-WebRequest -Uri $PluginAsset.browser_download_url -OutFile $TmpPluginFile
      Assert-Sha256 $ExpectedSums $RequireSums $TmpPluginFile $AssetName
    } elseif ($ManifestAsset) {
      throw "Release $Tag is missing required plugin asset $AssetName listed in plugin-manifest.json"
    } else {
      if ([string]::IsNullOrWhiteSpace($Tag)) {
        throw "Release metadata is missing tag_name and plugin asset $AssetName."
      }
      Invoke-WebRequest -Uri "https://raw.githubusercontent.com/$Repo/$Tag/plugin/$FileName" -OutFile $TmpPluginFile
    }
  }

  New-Item -ItemType Directory -Force -Path (Join-Path $Dir "bin") | Out-Null
  $StageToken = [System.Guid]::NewGuid().ToString("N")
  $StagePlugin = Join-Path $Dir ".plugin-stage-$StageToken"
  $BackupPlugin = Join-Path $Dir ".plugin-backup-$StageToken"
  $DestPlugin = Join-Path $Dir "plugin"
  $DestBin = Join-Path $Dir "bin\agyrs-omp.exe"
  $DestPkg = Join-Path $Dir "package.json"

  New-Item -ItemType Directory -Force -Path $StagePlugin | Out-Null
  foreach ($FileName in $PluginFiles) {
    Copy-Item -Force (Join-Path $TmpDir "plugin-$FileName") (Join-Path $StagePlugin $FileName)
  }

  $HadPlugin = Test-Path $DestPlugin
  if ($HadPlugin) {
    Move-Item -Force $DestPlugin $BackupPlugin
  }
  try {
    Move-Item -Force $StagePlugin $DestPlugin
    Move-Item -Force $TmpPkg $DestPkg
    Move-Item -Force $TmpBin $DestBin
  } catch {
    if (Test-Path $DestPlugin) { Remove-Item -Recurse -Force $DestPlugin -ErrorAction SilentlyContinue }
    if ($HadPlugin -and (Test-Path $BackupPlugin)) {
      Move-Item -Force $BackupPlugin $DestPlugin -ErrorAction SilentlyContinue
    }
    if (Test-Path $StagePlugin) { Remove-Item -Recurse -Force $StagePlugin -ErrorAction SilentlyContinue }
    throw
  }
  if (Test-Path $BackupPlugin) { Remove-Item -Recurse -Force $BackupPlugin -ErrorAction SilentlyContinue }

  if (-not $NoLink) {
    if (Get-Command omp -ErrorAction SilentlyContinue) {
      Write-Log "Linking plugin into Oh-My-Pi (omp plugin link)..."
      omp plugin link $Dir
    } else {
      Write-Log "Note: 'omp' not found in PATH. Once installed, run: omp plugin link `"$Dir`""
    }
  }

  if (Get-Command agy -ErrorAction SilentlyContinue) {
    Write-Log "Verifying Antigravity ACP and caching models..."
    try { & $DestBin doctor | Out-Null; Write-Log "Model cache ready!" } catch { Write-Log "Run 'agy login' or '/agyrs login' to authenticate." }
  }

  Write-Log "Installed successfully! Start OMP with:"
  Write-Host "  omp --model antigravity-acp/gemini-4-neon"
} finally {
  if (Test-Path $TmpDir) { Remove-Item -Recurse -Force $TmpDir }
}
