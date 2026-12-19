param(
  [string]$Version = "latest",
  [string]$Dir = (Join-Path $HOME ".omp\agent\agyrs-omp\plugin"),
  [switch]$NoLink,
  [switch]$Uninstall
)

$ErrorActionPreference = "Stop"
$Repo = "ve3dy/agyRS-omp"
$Asset = "agyrs-omp-windows-x64.zip"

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

$ArchiveAsset = $Release.assets | Where-Object { $_.name -eq $Asset } | Select-Object -First 1
if (-not $ArchiveAsset) {
  throw "Release $Tag does not contain $Asset. Install from source with git + cargo."
}

$SumsAsset = $Release.assets | Where-Object { $_.name -eq "SHA256SUMS.txt" } | Select-Object -First 1

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("agyrs-omp-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir | Out-Null

try {
  $TmpArchive = Join-Path $TmpDir $Asset
  $TmpExtract = Join-Path $TmpDir "extract"

  Write-Log "Downloading agyRS-omp $Tag ($Asset)..."
  Invoke-WebRequest -Uri $ArchiveAsset.browser_download_url -OutFile $TmpArchive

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

  Assert-Sha256 $ExpectedSums $RequireSums $TmpArchive $Asset

  Add-Type -AssemblyName System.IO.Compression.FileSystem
  $Zip = [System.IO.Compression.ZipFile]::OpenRead($TmpArchive)
  $HasBin = $false
  $HasPkg = $false
  $HasIndex = $false
  try {
    foreach ($Entry in $Zip.Entries) {
      $RawName = $Entry.FullName
      if ([string]::IsNullOrWhiteSpace($RawName) -or $RawName.StartsWith("/") -or $RawName.Contains("..") -or $RawName.Contains("\") -or $RawName.Contains(":")) {
        throw "Refusing unsafe entry '$RawName' in release archive."
      }
      $Norm = ($RawName -replace '^\./', '').TrimEnd('/')
      if ([string]::IsNullOrEmpty($Norm)) { continue }
      if ($RawName.EndsWith("/")) {
        if ($Norm -notin @("bin", "plugin")) {
          throw "Unexpected directory '$RawName' in release archive."
        }
        continue
      }
      if ($Norm -eq "bin/agyrs-omp.exe") {
        $HasBin = $true
      } elseif ($Norm -eq "package.json") {
        $HasPkg = $true
      } elseif ($Norm.StartsWith("plugin/")) {
        $JsName = $Norm.Substring(7)
        Assert-ValidPluginFilename $JsName
        if ($JsName -eq "index.js") { $HasIndex = $true }
      } else {
        throw "Unexpected entry '$RawName' in release archive."
      }
    }
  } finally {
    $Zip.Dispose()
  }

  if (-not $HasBin) { throw "Release archive is missing bin/agyrs-omp.exe." }
  if (-not $HasPkg) { throw "Release archive is missing package.json." }
  if (-not $HasIndex) { throw "Release archive is missing plugin/index.js." }

  Expand-Archive -LiteralPath $TmpArchive -DestinationPath $TmpExtract -Force

  $ExtractedBin = Join-Path $TmpExtract "bin\agyrs-omp.exe"
  $ExtractedPkg = Join-Path $TmpExtract "package.json"
  $ExtractedPluginDir = Join-Path $TmpExtract "plugin"
  if (-not (Test-Path -Path $ExtractedBin -PathType Leaf)) { throw "Extracted archive missing bin\agyrs-omp.exe." }
  if (-not (Test-Path -Path $ExtractedPkg -PathType Leaf)) { throw "Extracted archive missing package.json." }
  if (-not (Test-Path -Path (Join-Path $ExtractedPluginDir "index.js") -PathType Leaf)) { throw "Extracted archive missing plugin\index.js." }

  $BinDir = Join-Path $Dir "bin"
  New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
  # Opportunistically clean up old side-by-side binaries left from previous upgrades while OMP was open.
  Get-ChildItem -LiteralPath $BinDir -Filter "agyrs-omp.exe.old-*" -File -ErrorAction SilentlyContinue |
    Remove-Item -Force -ErrorAction SilentlyContinue

  $StageToken = [System.Guid]::NewGuid().ToString("N")
  $StagePlugin = Join-Path $Dir ".plugin-stage-$StageToken"
  $BackupPlugin = Join-Path $Dir ".plugin-backup-$StageToken"
  $BackupPkg = Join-Path $Dir ".package.json.backup-$StageToken"
  $BackupBin = Join-Path $BinDir "agyrs-omp.exe.old-$StageToken"
  $DestPlugin = Join-Path $Dir "plugin"
  $DestBin = Join-Path $BinDir "agyrs-omp.exe"
  $DestPkg = Join-Path $Dir "package.json"

  New-Item -ItemType Directory -Force -Path $StagePlugin | Out-Null
  foreach ($Item in (Get-ChildItem -LiteralPath $ExtractedPluginDir -File)) {
    Assert-ValidPluginFilename $Item.Name
    Copy-Item -Force -LiteralPath $Item.FullName -Destination (Join-Path $StagePlugin $Item.Name)
  }

  $HadPlugin = Test-Path $DestPlugin
  $HadPkg = Test-Path $DestPkg
  $HadBin = Test-Path $DestBin
  if ($HadPlugin) {
    Move-Item -Force $DestPlugin $BackupPlugin
  }
  if ($HadPkg) {
    Move-Item -Force $DestPkg $BackupPkg
  }
  # Windows allows renaming a running .exe aside, whereas overwriting it in place fails.
  if ($HadBin) {
    Move-Item -Force $DestBin $BackupBin
  }
  try {
    Move-Item -Force $StagePlugin $DestPlugin
    Move-Item -Force $ExtractedPkg $DestPkg
    Move-Item -Force $ExtractedBin $DestBin
  } catch {
    if (Test-Path $DestPlugin) { Remove-Item -Recurse -Force $DestPlugin -ErrorAction SilentlyContinue }
    if ($HadPlugin -and (Test-Path $BackupPlugin)) {
      Move-Item -Force $BackupPlugin $DestPlugin -ErrorAction SilentlyContinue
    }
    if ($HadPkg -and (Test-Path $BackupPkg)) {
      Move-Item -Force $BackupPkg $DestPkg -ErrorAction SilentlyContinue
    }
    if ($HadBin -and (Test-Path $BackupBin)) {
      if (Test-Path $DestBin) { Remove-Item -Force $DestBin -ErrorAction SilentlyContinue }
      Move-Item -Force $BackupBin $DestBin -ErrorAction SilentlyContinue
    }
    if (Test-Path $StagePlugin) { Remove-Item -Recurse -Force $StagePlugin -ErrorAction SilentlyContinue }
    throw
  }
  if (Test-Path $BackupPlugin) { Remove-Item -Recurse -Force $BackupPlugin -ErrorAction SilentlyContinue }
  if (Test-Path $BackupPkg) { Remove-Item -Force $BackupPkg -ErrorAction SilentlyContinue }
  if (Test-Path $BackupBin) { Remove-Item -Force $BackupBin -ErrorAction SilentlyContinue }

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
