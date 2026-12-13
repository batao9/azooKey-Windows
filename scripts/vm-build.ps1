param(
  [Parameter(Mandatory = $true)][string]$SourceTarPath,
  [Parameter(Mandatory = $true)][string]$SourceDir,
  [Parameter(Mandatory = $true)][string]$ArtifactDir,
  [Parameter(Mandatory = $true)][string]$HostTimestampUtc,
  [Parameter(Mandatory = $true)][string]$BuildNumber,
  [Parameter(Mandatory = $true)][string]$BuildRevision,
  [Parameter(Mandatory = $true)][AllowEmptyString()][string]$BuildBaseVersion,
  [Parameter(Mandatory = $true)][string]$BuildBranch,
  [string]$CacheRootBase64 = ""
)

$ErrorActionPreference = "Stop"
Add-Type -TypeDefinition 'using System.Runtime.InteropServices; public static class VmBuildAwake { [DllImport("kernel32.dll", SetLastError=true)] public static extern uint SetThreadExecutionState(uint flags); }'
if ([VmBuildAwake]::SetThreadExecutionState([uint32]2147483649) -eq 0) { throw "Failed to keep the build thread awake" }
try {
$env:Path += ";$env:USERPROFILE\\.cargo\\bin"
$env:AZOOKEY_BUILD_CHANNEL = "validation"
$env:AZOOKEY_BUILD_NUMBER = $BuildNumber
$env:AZOOKEY_BUILD_REVISION = $BuildRevision
if ([string]::IsNullOrWhiteSpace($BuildBaseVersion)) {
  Remove-Item Env:AZOOKEY_BUILD_BASE_VERSION -ErrorAction SilentlyContinue
} else {
  $env:AZOOKEY_BUILD_BASE_VERSION = $BuildBaseVersion
}
$env:GITHUB_REF_NAME = $BuildBranch

$LLAMA_CUDA_URL = "https://github.com/fkunn1326/llama.cpp/releases/download/b4846/llama-b4846-bin-win-cuda-cu12.4-x64.zip"
$LLAMA_VULKAN_URL = "https://github.com/fkunn1326/llama.cpp/releases/download/b4846/llama-b4846-bin-win-vulkan-x64.zip"
$ZENZ_MODEL_URL = "https://huggingface.co/Miwa-Keita/zenz-v3-small-gguf/resolve/main/ggml-model-Q5_K_M.gguf"
$downloadAllAssets = $env:DOWNLOAD_ALL_ASSETS -eq "1"
$cacheRoot = if ($CacheRootBase64) { [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($CacheRootBase64)) } else { Join-Path $env:LOCALAPPDATA 'Azookey\vm-cache' }

function Sync-GuestClock {
  param([string]$TimestampUtc)

  try {
    $styles = [Globalization.DateTimeStyles]::AssumeUniversal -bor [Globalization.DateTimeStyles]::AdjustToUniversal
    $targetUtc = [DateTime]::Parse($TimestampUtc, [Globalization.CultureInfo]::InvariantCulture, $styles)
    $currentUtc = (Get-Date).ToUniversalTime()
    $deltaSeconds = [Math]::Abs(($targetUtc - $currentUtc).TotalSeconds)

    if ($deltaSeconds -gt 30) {
      Write-Host "syncing guest clock from $($currentUtc.ToString('o')) to $($targetUtc.ToString('o'))"
      Set-Date -Date $targetUtc.ToLocalTime() | Out-Null
      Write-Host "guest clock updated to $(((Get-Date).ToUniversalTime()).ToString('o'))"
    } else {
      Write-Host "guest clock already in sync"
    }
  } catch {
    throw "Failed to synchronize guest clock to host UTC: $($_.Exception.Message)"
  }
}

function Download-Extract {
  param(
    [string]$Url,
    [string]$DestFolder
  )
  $tempZip = Join-Path $env:TEMP ([System.IO.Path]::GetRandomFileName() + ".zip")
  Invoke-WebRequest -Uri $Url -OutFile $tempZip
  New-Item -Path $DestFolder -ItemType Directory -Force | Out-Null
  Expand-Archive -Path $tempZip -DestinationPath $DestFolder -Force
  Remove-Item $tempZip -Force
}

function Copy-TreeIfExists {
  param(
    [string]$SourceDir,
    [string]$DestDir
  )
  if (!(Test-Path $SourceDir)) {
    return $false
  }
  New-Item -Path $DestDir -ItemType Directory -Force | Out-Null
  Copy-Item -Path (Join-Path $SourceDir "*") -Destination $DestDir -Recurse -Force
  return $true
}

function Replace-TreeFromCache {
  param(
    [string]$CacheDir,
    [string]$DestDir,
    [string]$Label
  )
  if (!(Test-Path $CacheDir)) {
    return $false
  }
  if (Test-Path $DestDir) {
    Remove-Item -Path $DestDir -Recurse -Force
  }
  New-Item -Path (Split-Path $DestDir -Parent) -ItemType Directory -Force | Out-Null
  Copy-Item -Path $CacheDir -Destination $DestDir -Recurse -Force
  Write-Host "reused $Label from cache"
  return $true
}

if (Test-Path $SourceDir) {
  Remove-Item -Recurse -Force $SourceDir
}
New-Item -Path $SourceDir -ItemType Directory -Force | Out-Null

tar -xzf $SourceTarPath -C $SourceDir
if ($LASTEXITCODE -ne 0) { throw "source archive extraction failed with exit code $LASTEXITCODE" }
Set-Location $SourceDir
Write-Host "source extracted: $SourceDir"
Sync-GuestClock -TimestampUtc $HostTimestampUtc
. (Join-Path $SourceDir 'scripts\vm-runtime.ps1')

$llamaCpuDir = Join-Path $SourceDir "llama_cpu"
$llamaCudaDir = Join-Path $SourceDir "llama_cuda"
$llamaVulkanDir = Join-Path $SourceDir "llama_vulkan"
$zenzPath = Join-Path $SourceDir "zenz.gguf"
$emojiDictDir = Join-Path $SourceDir "server-swift\\azooKey_emoji_dictionary_storage\\EmojiDictionary"
$mainDictDir = Join-Path $SourceDir "server-swift\\azooKey_dictionary_storage\\Dictionary"

$llamaCpuDir = Copy-LlamaCpuRuntimeForBuild -CacheRoot $cacheRoot -SourceDir $SourceDir
$llamaCpuAvx2Dir = Copy-LlamaCpuAvx2RuntimeForBuild -CacheRoot $cacheRoot -SourceDir $SourceDir
Write-Host "prepared validated llama cpu and avx2 assets"

if ($downloadAllAssets) {
  if (!(Test-Path (Join-Path $llamaCudaDir "llama.dll"))) {
    if (Copy-TreeIfExists -SourceDir (Join-Path $cacheRoot "llama_cuda") -DestDir $llamaCudaDir) {
      Write-Host "reused llama cuda assets from cache"
    } else {
      Write-Host "downloading llama cuda assets"
      Download-Extract -Url $LLAMA_CUDA_URL -DestFolder $llamaCudaDir
    }
  }
  if (!(Test-Path (Join-Path $llamaVulkanDir "llama.dll"))) {
    if (Copy-TreeIfExists -SourceDir (Join-Path $cacheRoot "llama_vulkan") -DestDir $llamaVulkanDir) {
      Write-Host "reused llama vulkan assets from cache"
    } else {
      Write-Host "downloading llama vulkan assets"
      Download-Extract -Url $LLAMA_VULKAN_URL -DestFolder $llamaVulkanDir
    }
  }
  if (!(Test-Path $zenzPath)) {
    $cachedZenzPath = Join-Path $cacheRoot "zenz.gguf"
    if (Test-Path $cachedZenzPath) {
      Copy-Item $cachedZenzPath -Destination $zenzPath -Force
      Write-Host "reused zenz model from cache"
    } else {
      Write-Host "downloading zenz model"
      Invoke-WebRequest -Uri $ZENZ_MODEL_URL -OutFile $zenzPath
    }
  }
} else {
  # Fast local build mode: create minimum assets required by post_build copy steps.
  New-Item -Path $llamaCudaDir -ItemType Directory -Force | Out-Null
  New-Item -Path $llamaVulkanDir -ItemType Directory -Force | Out-Null

  if (!(Test-Path (Join-Path $llamaCudaDir "llama.dll"))) {
    if (!(Copy-TreeIfExists -SourceDir (Join-Path $cacheRoot "llama_cuda") -DestDir $llamaCudaDir)) {
      Copy-Item (Join-Path $llamaCpuDir "llama.dll") -Destination (Join-Path $llamaCudaDir "llama.dll") -Force
    }
  }
  if (!(Test-Path (Join-Path $llamaVulkanDir "llama.dll"))) {
    if (!(Copy-TreeIfExists -SourceDir (Join-Path $cacheRoot "llama_vulkan") -DestDir $llamaVulkanDir)) {
      Copy-Item (Join-Path $llamaCpuDir "llama.dll") -Destination (Join-Path $llamaVulkanDir "llama.dll") -Force
    }
  }
  if (!(Test-Path $zenzPath)) {
    $cachedZenzPath = Join-Path $cacheRoot "zenz.gguf"
    if (Test-Path $cachedZenzPath) {
      Copy-Item $cachedZenzPath -Destination $zenzPath -Force
    } else {
      New-Item -Path $zenzPath -ItemType File -Force | Out-Null
    }
  }
}

Copy-Item (Join-Path $llamaCpuDir "llama.lib") -Destination (Join-Path $SourceDir "server-swift") -Force

$cachedEmojiDictDir = Join-Path $cacheRoot "server-swift\\azooKey_emoji_dictionary_storage\\EmojiDictionary"
$cachedMainDictDir = Join-Path $cacheRoot "server-swift\\azooKey_dictionary_storage\\Dictionary"

# NOTE:
# WSL(tar) -> Windows(tar -xzf) で日本語ファイル名が壊れる環境があるため、
# 辞書は Windows 側 clone のキャッシュを優先して上書きする。
if (!(Replace-TreeFromCache -CacheDir $cachedEmojiDictDir -DestDir $emojiDictDir -Label "emoji dictionary")) {
  Write-Host "emoji dictionary cache not found; using extracted source files"
}
if (!(Replace-TreeFromCache -CacheDir $cachedMainDictDir -DestDir $mainDictDir -Label "main dictionary")) {
  Write-Host "main dictionary cache not found; using extracted source files"
}

if (!(Test-Path $emojiDictDir)) {
  throw "EmojiDictionary not found in source/cache"
}
if (!(Test-Path $mainDictDir)) {
  throw "Dictionary not found in source/cache"
}
if ((Get-ChildItem -Path $emojiDictDir -Recurse -File -ErrorAction SilentlyContinue | Measure-Object).Count -eq 0) {
  throw "EmojiDictionary is empty"
}
if ((Get-ChildItem -Path $mainDictDir -Recurse -File -ErrorAction SilentlyContinue | Measure-Object).Count -eq 0) {
  throw "Dictionary is empty"
}
$katakanaProbe = Join-Path $mainDictDir ("p\\" + "p_" + [char]0x30A2 + ".csv")
if (!(Test-Path $katakanaProbe)) {
  throw "Dictionary filename encoding appears broken (missing p_ア.csv)."
}

$swiftUsrDir = $null
if ($env:RESOLVED_SWIFT_BUILD) {
  $swiftVersionDir = $env:RESOLVED_SWIFT_BUILD -replace "-RELEASE$", ""
  $candidate = Join-Path $env:LOCALAPPDATA ("Programs\\Swift\\Platforms\\" + $swiftVersionDir + "\\Windows.platform\\Developer\\SDKs\\Windows.sdk\\usr")
  if (Test-Path $candidate) {
    $swiftUsrDir = $candidate
  }
}
if (-not $swiftUsrDir) {
  $swiftPlatformsRoot = Join-Path $env:LOCALAPPDATA "Programs\\Swift\\Platforms"
  $swiftPlatformDir = Get-ChildItem -Path $swiftPlatformsRoot -Directory -ErrorAction SilentlyContinue |
    Sort-Object Name -Descending |
    Select-Object -First 1
  if ($swiftPlatformDir) {
    $candidate = Join-Path $swiftPlatformDir.FullName "Windows.platform\\Developer\\SDKs\\Windows.sdk\\usr"
    if (Test-Path $candidate) {
      $swiftUsrDir = $candidate
    }
  }
}
if ($swiftUsrDir) {
  [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
  $ucrtModulemapUrl = "https://gist.githubusercontent.com/fkunn1326/ef8be2217082302b291f2b8d4178194a/raw/c424968c250afcd5afa1131aea1329dc0744a7f9/ucrt.modulemap"
  $ucrtModulemapDest = Join-Path $swiftUsrDir "share\\ucrt.modulemap"
  try {
    Invoke-WebRequest -Uri $ucrtModulemapUrl -OutFile $ucrtModulemapDest
    Write-Host "updated swift ucrt.modulemap: $ucrtModulemapDest"
  } catch {
    if (!(Test-Path $ucrtModulemapDest)) {
      throw
    }
    Write-Host "failed to refresh swift ucrt.modulemap; using existing file: $ucrtModulemapDest"
  }
} else {
  throw "Swift Windows SDK usr directory not found"
}

$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\\Installer\\vswhere.exe"
if (Test-Path $vswhere) {
  $vsInstallPath = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
  if ($LASTEXITCODE -ne 0) { throw "vswhere failed with exit code $LASTEXITCODE" }
  if (![string]::IsNullOrWhiteSpace($vsInstallPath)) {
    $vsDevCmd = Join-Path $vsInstallPath "Common7\\Tools\\VsDevCmd.bat"
    if (Test-Path $vsDevCmd) {
      cmd.exe /s /c "`"$vsDevCmd`" -arch=x64 -host_arch=x64 >nul && set" | ForEach-Object {
        if ($_ -match "^(.*?)=(.*)$") {
          Set-Item -Path ("Env:" + $matches[1]) -Value $matches[2]
        }
      }
      if ($LASTEXITCODE -ne 0) { throw "VsDevCmd failed with exit code $LASTEXITCODE" }
      Write-Host "loaded Visual Studio build environment"
    } else {
      Write-Host "VsDevCmd.bat not found; continuing without Visual Studio build environment"
    }
  } else {
    Write-Host "Visual Studio VC tools not found; continuing without Visual Studio build environment"
  }
} else {
  Write-Host "vswhere.exe not found; continuing without Visual Studio build environment"
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
  throw "cargo command not found"
}
if (-not (Get-Command cargo-make -ErrorAction SilentlyContinue)) {
  Write-Host "installing cargo-make"
  cargo install --locked cargo-make
  if ($LASTEXITCODE -ne 0) { throw "cargo install cargo-make failed with exit code $LASTEXITCODE" }
}

Set-Location (Join-Path $SourceDir "frontend")
Write-Host "running npm ci"
npm.cmd ci --prefer-offline --no-audit
if ($LASTEXITCODE -ne 0) { throw "npm ci failed with exit code $LASTEXITCODE" }

Set-Location $SourceDir
Write-Host "running cargo make build --release"
cargo make build --release
if ($LASTEXITCODE -ne 0) { throw "cargo make build failed with exit code $LASTEXITCODE" }

New-Item -Path $ArtifactDir -ItemType Directory -Force | Out-Null
Copy-Item (Join-Path $SourceDir "build\\azookey-setup.exe") -Destination (Join-Path $ArtifactDir "azookey-setup.exe") -Force
Copy-Item (Join-Path $SourceDir "build\\build-info.json") -Destination (Join-Path $ArtifactDir "build-info.json") -Force
Write-Host "build finished: $ArtifactDir\\azookey-setup.exe"
} finally {
  [void][VmBuildAwake]::SetThreadExecutionState([uint32]2147483648)
}
