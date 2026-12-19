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
  if ($SumsAsset) {
    $TmpSums = Join-Path $TmpDir "SHA256SUMS.txt"
    Invoke-WebRequest -Uri $SumsAsset.browser_download_url -OutFile $TmpSums
    foreach ($Line in (Get-Content $TmpSums)) {
      if ($Line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+)$') {
        $ExpectedSums[$Matches[2].Trim()] = $Matches[1].ToLowerInvariant()
      }
    }
  }

  if ($ExpectedSums.ContainsKey($Asset)) {
    $Actual = (Get-FileHash -Path $TmpBin -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Actual -ne $ExpectedSums[$Asset]) { throw "SHA-256 mismatch for $Asset" }
  }

  $PluginFiles = @("index.js")
  if ($ManifestAsset) {
    $TmpManifest = Join-Path $TmpDir "plugin-manifest.json"
    Invoke-WebRequest -Uri $ManifestAsset.browser_download_url -OutFile $TmpManifest
    if ($ExpectedSums.ContainsKey("plugin-manifest.json")) {
      $Actual = (Get-FileHash -Path $TmpManifest -Algorithm SHA256).Hash.ToLowerInvariant()
      if ($Actual -ne $ExpectedSums["plugin-manifest.json"]) { throw "SHA-256 mismatch for plugin-manifest.json" }
    }
    $ParsedManifest = Get-Content -Raw $TmpManifest | ConvertFrom-Json
    if ($ParsedManifest.files -and $ParsedManifest.files.Count -gt 0) {
      $PluginFiles = @($ParsedManifest.files)
    }
  }

  foreach ($FileName in $PluginFiles) {
    if ($FileName -notmatch '^[a-zA-Z0-9._-]+\.js$' -or $FileName.Contains("..")) {
      throw "Invalid plugin filename in manifest: $FileName"
    }
    $AssetName = "plugin-$FileName"
    $TmpPluginFile = Join-Path $TmpDir $AssetName
    $PluginAsset = $Release.assets | Where-Object { $_.name -eq $AssetName } | Select-Object -First 1
    if ($PluginAsset) {
      Invoke-WebRequest -Uri $PluginAsset.browser_download_url -OutFile $TmpPluginFile
      if ($ExpectedSums.ContainsKey($AssetName)) {
        $Actual = (Get-FileHash -Path $TmpPluginFile -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($Actual -ne $ExpectedSums[$AssetName]) { throw "SHA-256 mismatch for $AssetName" }
      }
    } else {
      Invoke-WebRequest -Uri "https://raw.githubusercontent.com/$Repo/$Tag/plugin/$FileName" -OutFile $TmpPluginFile
    }
  }

  if ($PkgAsset) {
    Invoke-WebRequest -Uri $PkgAsset.browser_download_url -OutFile $TmpPkg
    if ($ExpectedSums.ContainsKey("package.json")) {
      $Actual = (Get-FileHash -Path $TmpPkg -Algorithm SHA256).Hash.ToLowerInvariant()
      if ($Actual -ne $ExpectedSums["package.json"]) { throw "SHA-256 mismatch for package.json" }
    }
  } else {
    Invoke-WebRequest -Uri "https://raw.githubusercontent.com/$Repo/$Tag/package.json" -OutFile $TmpPkg
  }

  New-Item -ItemType Directory -Force -Path (Join-Path $Dir "bin") | Out-Null
  New-Item -ItemType Directory -Force -Path (Join-Path $Dir "plugin") | Out-Null

  $DestBin = Join-Path $Dir "bin\agyrs-omp.exe"
  Move-Item -Force $TmpBin $DestBin
  foreach ($FileName in $PluginFiles) {
    Move-Item -Force (Join-Path $TmpDir "plugin-$FileName") (Join-Path $Dir "plugin\$FileName")
  }
  Move-Item -Force $TmpPkg (Join-Path $Dir "package.json")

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
