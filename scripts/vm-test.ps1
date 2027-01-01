param(
  [Parameter(Mandatory = $true)][string]$SourceTarPath,
  [Parameter(Mandatory = $true)][string]$SourceDir,
  [Parameter(Mandatory = $true)][string]$HostTimestampUtc,
  [Parameter(Mandatory = $false)][string]$CargoTestPackage = "azookey-windows",
  [Parameter(Mandatory = $false)][string]$CargoTestFilter = "composition",
  [Parameter(Mandatory = $false)][string]$SwiftTestFilter = "",
  [Parameter(Mandatory = $false)][int]$SwiftTestIterations = 1,
  [Parameter(Mandatory = $false)][ValidateRange(1,16)][int]$SwiftTestJobs = 2,
  [Parameter(Mandatory = $false)][ValidateSet(0,1)][int]$SingleDictionary = 0,
  [Parameter(Mandatory = $false)][string]$SwiftVendorTarPath = "",
  [string]$CacheRootBase64 = "",
  [switch]$UseZenzaiModel
)

$ErrorActionPreference = "Stop"
# Preserve Japanese candidate evidence when PowerShell writes to SSH stdout.
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Add-Type -TypeDefinition 'using System.Runtime.InteropServices; public static class VmClientTestAwake { [DllImport("kernel32.dll", SetLastError=true)] public static extern uint SetThreadExecutionState(uint flags); }'
if ([VmClientTestAwake]::SetThreadExecutionState([uint32]2147483649) -eq 0) { throw "Failed to keep the test thread awake" }
try {
$env:Path += ";$env:USERPROFILE\.cargo\bin"
$env:RUST_BACKTRACE = "1"
$cacheRoot = if ($CacheRootBase64) { [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($CacheRootBase64)) } else { Join-Path $env:LOCALAPPDATA 'Azookey\vm-cache' }
if ($CargoTestPackage -notmatch '^[A-Za-z0-9_-]+$') { throw "Invalid Cargo test package name: $CargoTestPackage" }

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

function Copy-TreeIfExists {
  param(
    [string]$SourceDir,
    [string]$DestDir,
    [string]$Label
  )
  if (!(Test-Path $SourceDir)) {
    return $false
  }
  if (Test-Path $DestDir) {
    Remove-Item -Path $DestDir -Recurse -Force
  }
  New-Item -Path (Split-Path $DestDir -Parent) -ItemType Directory -Force | Out-Null
  Copy-Item -Path $SourceDir -Destination $DestDir -Recurse -Force
  Write-Host "reused $Label from cache"
  return $true
}

function Initialize-SwiftTestEnvironment {
  # Apply long-path support only to Git children of this test process.
  $configIndex = if ($env:GIT_CONFIG_COUNT) { [int]$env:GIT_CONFIG_COUNT } else { 0 }
  Set-Item -Path ("Env:GIT_CONFIG_KEY_" + $configIndex) -Value "core.longpaths"
  Set-Item -Path ("Env:GIT_CONFIG_VALUE_" + $configIndex) -Value "true"
  $env:GIT_CONFIG_COUNT = [string]($configIndex + 1)

  $useAvx2Runtime = ($SwiftTestFilter -eq 'zenzBackendABEvaluation') -or ($env:AZOOKEY_TEST_USE_AVX2 -eq '1')
  $resolvedRuntimeDir = if ($useAvx2Runtime) {
    Resolve-LlamaCpuAvx2Runtime -CacheRoot $cacheRoot -SourceDir $SourceDir
  } else {
    Resolve-LlamaCpuRuntime -CacheRoot $cacheRoot -SourceDir $SourceDir
  }
  # Stage into an owned directory inside $SourceDir so overlaying libzenzinfer.dll never mutates external cache.
  $stagedName = if ($useAvx2Runtime) { '.staged-runtime-avx2' } else { '.staged-runtime-avx' }
  $zenzVariant = if ($useAvx2Runtime) { 'avx2' } else { 'avx' }
  $stagedRuntimeDir = Join-Path $SourceDir $stagedName
  if (Test-Path $stagedRuntimeDir) { Remove-Item -Path $stagedRuntimeDir -Recurse -Force }
  New-Item -Path $stagedRuntimeDir -ItemType Directory -Force | Out-Null
  Copy-Item -Path (Join-Path $resolvedRuntimeDir '*') -Destination $stagedRuntimeDir -Recurse -Force
  $zenzOverlay = Copy-ZenzInferRuntimeOverlay -CacheRoot $cacheRoot -SourceDir $SourceDir -TargetDir $stagedRuntimeDir -Variant $zenzVariant
  $script:llamaCpuRuntimeDir = $stagedRuntimeDir
  $llamaLibCache = Join-Path $script:llamaCpuRuntimeDir "llama.lib"
  $llamaLibDest = Join-Path $SourceDir "server-swift\llama.lib"
  Copy-Item $llamaLibCache -Destination $llamaLibDest -Force
  $env:Path = $script:llamaCpuRuntimeDir + ";" + $env:Path
  Write-Host "prepared llama CPU runtime (avx2=$useAvx2Runtime, zenzinfer=$($zenzOverlay -ne $null)) and linker input"
  if ($UseZenzaiModel) {
    $model = Copy-ZenzCpuModel -CacheRoot $cacheRoot -SourceDir $SourceDir
    $env:AZOOKEY_ZENZAI_TEST_MODEL = $model
    Write-Host "real Zenzai test model sha256=$((Get-FileHash -LiteralPath $model -Algorithm SHA256).Hash)"
  }

  $emojiDictDir = Join-Path $SourceDir "server-swift\azooKey_emoji_dictionary_storage\EmojiDictionary"
  $mainDictDir = Join-Path $SourceDir "server-swift\azooKey_dictionary_storage\Dictionary"
  $cachedEmojiDictDir = Join-Path $cacheRoot "server-swift\azooKey_emoji_dictionary_storage\EmojiDictionary"
  $cachedMainDictDir = Join-Path $cacheRoot "server-swift\azooKey_dictionary_storage\Dictionary"

  if (!(Replace-TreeFromCache -CacheDir $cachedEmojiDictDir -DestDir $emojiDictDir -Label "emoji dictionary")) {
    Write-Host "emoji dictionary cache not found; using extracted source files"
  }
  if (!(Replace-TreeFromCache -CacheDir $cachedMainDictDir -DestDir $mainDictDir -Label "main dictionary")) {
    Write-Host "main dictionary cache not found; using extracted source files"
  }

  $dictionaryArgs = @('--source', $mainDictDir, '--output', (Join-Path $SourceDir 'target/azookey-english-dictionary/Dictionary'))
  if ($SingleDictionary -eq 1) { $dictionaryArgs += '--single-mode' }
  & node (Join-Path $SourceDir "scripts/generate-english-dictionary.mjs") @dictionaryArgs
  if ($LASTEXITCODE -ne 0) { throw "English dictionary generation failed: $LASTEXITCODE" }

  $cachedSwiftBuildDir = Join-Path $cacheRoot "server-swift\.build"
  $sourceSwiftBuildDir = Join-Path $SourceDir "server-swift\.build"
  Copy-TreeIfExists -SourceDir (Join-Path $cachedSwiftBuildDir "checkouts") -DestDir (Join-Path $sourceSwiftBuildDir "checkouts") -Label "swiftpm checkouts" | Out-Null
  Copy-TreeIfExists -SourceDir (Join-Path $cachedSwiftBuildDir "repositories") -DestDir (Join-Path $sourceSwiftBuildDir "repositories") -Label "swiftpm repositories" | Out-Null
  if (Test-Path (Join-Path $cachedSwiftBuildDir "workspace-state.json")) {
    New-Item -Path $sourceSwiftBuildDir -ItemType Directory -Force | Out-Null
    Copy-Item (Join-Path $cachedSwiftBuildDir "workspace-state.json") -Destination (Join-Path $sourceSwiftBuildDir "workspace-state.json") -Force
    Write-Host "reused swiftpm workspace state from cache"
  }

  $swiftUsrDir = $null
  if ($env:RESOLVED_SWIFT_BUILD) {
    $swiftVersionDir = $env:RESOLVED_SWIFT_BUILD -replace "-RELEASE$", ""
    $candidate = Join-Path $env:LOCALAPPDATA ("Programs\Swift\Platforms\" + $swiftVersionDir + "\Windows.platform\Developer\SDKs\Windows.sdk\usr")
    if (Test-Path $candidate) {
      $swiftUsrDir = $candidate
    }
  }
  if (-not $swiftUsrDir) {
    $swiftPlatformsRoot = Join-Path $env:LOCALAPPDATA "Programs\Swift\Platforms"
    $swiftPlatformDir = Get-ChildItem -Path $swiftPlatformsRoot -Directory -ErrorAction SilentlyContinue |
      Sort-Object Name -Descending |
      Select-Object -First 1
    if ($swiftPlatformDir) {
      $candidate = Join-Path $swiftPlatformDir.FullName "Windows.platform\Developer\SDKs\Windows.sdk\usr"
      if (Test-Path $candidate) {
        $swiftUsrDir = $candidate
      }
    }
  }
  if (-not $swiftUsrDir) {
    throw "Swift Windows SDK usr directory not found"
  }

  [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
  $ucrtModulemapUrl = "https://gist.githubusercontent.com/fkunn1326/ef8be2217082302b291f2b8d4178194a/raw/c424968c250afcd5afa1131aea1329dc0744a7f9/ucrt.modulemap"
  $ucrtModulemapDest = Join-Path $swiftUsrDir "share\ucrt.modulemap"
  try {
    Invoke-WebRequest -Uri $ucrtModulemapUrl -OutFile $ucrtModulemapDest
    Write-Host "updated swift ucrt.modulemap: $ucrtModulemapDest"
  } catch {
    if (!(Test-Path $ucrtModulemapDest)) {
      throw
    }
    Write-Host "failed to refresh swift ucrt.modulemap; using existing file: $ucrtModulemapDest"
  }

  $vsInitScript = $null
  $vsInitArgs = "-arch=x64 -host_arch=x64"
  $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
  if (Test-Path $vswhere) {
    $vsInstallPath = & $vswhere -latest -products '*' -property installationPath
    if ($LASTEXITCODE -ne 0) { throw "vswhere failed with exit code $LASTEXITCODE" }
    if (![string]::IsNullOrWhiteSpace($vsInstallPath)) {
      $candidate = Join-Path $vsInstallPath "Common7\Tools\VsDevCmd.bat"
      if (Test-Path $candidate) {
        $vsInitScript = $candidate
      }
    }
  }

  if (-not $vsInitScript) {
    $searchRoots = @(
      "C:\Program Files\Microsoft Visual Studio",
      "C:\Program Files (x86)\Microsoft Visual Studio"
    ) | Where-Object { Test-Path $_ }

    foreach ($root in $searchRoots) {
      $vsDevCmd = Get-ChildItem -Path $root -Filter VsDevCmd.bat -Recurse -ErrorAction SilentlyContinue |
        Sort-Object FullName |
        Select-Object -First 1 -ExpandProperty FullName
      if ($vsDevCmd) {
        $vsInitScript = $vsDevCmd
        break
      }
    }
  }

  if (-not $vsInitScript) {
    $searchRoots = @(
      "C:\Program Files\Microsoft Visual Studio",
      "C:\Program Files (x86)\Microsoft Visual Studio"
    ) | Where-Object { Test-Path $_ }

    foreach ($root in $searchRoots) {
      $vcVars = Get-ChildItem -Path $root -Filter vcvars64.bat -Recurse -ErrorAction SilentlyContinue |
        Sort-Object FullName |
        Select-Object -First 1 -ExpandProperty FullName
      if ($vcVars) {
        $vsInitScript = $vcVars
        $vsInitArgs = ""
        break
      }
    }
  }

  if ($vsInitScript) {
    $cmdLine = if ([string]::IsNullOrWhiteSpace($vsInitArgs)) {
      "`"$vsInitScript`" >nul && set"
    } else {
      "`"$vsInitScript`" $vsInitArgs >nul && set"
    }
    cmd.exe /s /c $cmdLine | ForEach-Object {
      if ($_ -match "^(.*?)=(.*)$") {
        Set-Item -Path ("Env:" + $matches[1]) -Value $matches[2]
      }
    }
    if ($LASTEXITCODE -ne 0) { throw "Visual Studio environment setup failed with exit code $LASTEXITCODE" }
    Write-Host "loaded Visual Studio build environment from $vsInitScript"
  } else {
    Write-Host "Visual Studio build environment not found; continuing without it"
  }

  $cppIncludePath = $null
  $cppSearchRoots = @()
  if ($vsInitScript) {
    $cppSearchRoots += (Split-Path (Split-Path (Split-Path $vsInitScript -Parent) -Parent) -Parent)
  }
  $cppSearchRoots += @(
    "C:\Program Files\Microsoft Visual Studio",
    "C:\Program Files (x86)\Microsoft Visual Studio"
  )

  foreach ($root in ($cppSearchRoots | Where-Object { $_ -and (Test-Path $_) } | Select-Object -Unique)) {
    $ccomplex = Get-ChildItem -Path $root -Filter ccomplex -Recurse -ErrorAction SilentlyContinue |
      Sort-Object FullName |
      Select-Object -First 1 -ExpandProperty FullName
    if ($ccomplex) {
      $cppIncludePath = Split-Path $ccomplex -Parent
      break
    }
  }

  if ($cppIncludePath) {
    Write-Host "detected C++ include path at $cppIncludePath"
  } else {
    Write-Host "ccomplex header not found; relying on _CRT_USE_C_COMPLEX_H workaround"
  }

  if (-not (Get-Command swift -ErrorAction SilentlyContinue)) {
    throw "swift command not found"
  }
}

function Invoke-SwiftPackageTests {
  param(
    [Parameter(Mandatory = $true)][string]$SwiftSourceDir,
    [Parameter(Mandatory = $false)][string]$TestFilter = "all",
    [Parameter(Mandatory = $false)][int]$Iterations = 1
  )

  $releaseDir = Join-Path $SwiftSourceDir ".build\x86_64-unknown-windows-msvc\release"
  if (!(Test-Path $releaseDir)) {
    throw "swift release build directory not found: $releaseDir"
  }

  $testBundle = Get-ChildItem -Path $releaseDir -Filter "*.xctest" -File -ErrorAction SilentlyContinue |
    Sort-Object Name |
    Select-Object -First 1
  if (-not $testBundle) {
    throw "swift test bundle (*.xctest) not found under $releaseDir"
  }

  $runnerExe = [System.IO.Path]::ChangeExtension($testBundle.FullName, ".exe")
  # The bundle is compiled once in this fresh source tree. Do not rewrite its
  # executable between benchmark launches while Windows may still scan/map it.
  if (!(Test-Path $runnerExe)) { Copy-Item $testBundle.FullName -Destination $runnerExe }

  $swiftRoot = Join-Path $env:LOCALAPPDATA "Programs\Swift"
  $runtimeDir = Get-ChildItem -Path (Join-Path $swiftRoot "Runtimes") -Directory -ErrorAction SilentlyContinue |
    Sort-Object Name -Descending |
    Select-Object -First 1
  if (-not $runtimeDir) {
    throw "Swift runtime directory not found under $swiftRoot"
  }

  $platformDir = Get-ChildItem -Path (Join-Path $swiftRoot "Platforms") -Directory -ErrorAction SilentlyContinue |
    Sort-Object Name -Descending |
    Select-Object -First 1
  if (-not $platformDir) {
    throw "Swift platform directory not found under $swiftRoot"
  }

  $swiftRuntimeBin = Join-Path $runtimeDir.FullName "usr\bin"
  $swiftToolchainBin = Split-Path (Get-Command swift).Source -Parent
  $xctestBin = Join-Path $platformDir.FullName "Windows.platform\Developer\Library\XCTest-development\usr\bin64"
  $testingBin = Join-Path $platformDir.FullName "Windows.platform\Developer\Library\Testing-development\usr\bin64"
  $llamaCpuDir = $script:llamaCpuRuntimeDir

  foreach ($requiredPath in @($swiftRuntimeBin, $swiftToolchainBin, $xctestBin, $testingBin, $llamaCpuDir)) {
    if (!(Test-Path $requiredPath)) {
      throw "required swift test runtime path not found: $requiredPath"
    }
  }

  $env:Path = @(
    $releaseDir,
    $llamaCpuDir,
    $swiftRuntimeBin,
    $swiftToolchainBin,
    $xctestBin,
    $testingBin,
    $env:Path
  ) -join ";"

  $runArgs = @("--testing-library", "swift-testing")
  if (![string]::IsNullOrWhiteSpace($TestFilter) -and $TestFilter -ne "all") {
    $runArgs += @("--filter", $TestFilter)
  }

  for ($iteration = 1; $iteration -le $Iterations; $iteration++) {
    Write-Host "running swift test runner iteration $iteration/$Iterations $runnerExe $($runArgs -join ' ')"
    Push-Location $releaseDir
    try {
      & $runnerExe @runArgs
    } finally {
      Pop-Location
    }

    if ($LASTEXITCODE -ne 0) {
      throw "swift test runner iteration $iteration/$Iterations failed with exit code $LASTEXITCODE"
    }
  }
  if ($TestFilter -match 'englishDictionary' -and $TestFilter -ne 'englishDictionaryPerformance') {
    $probeRoot = Join-Path $SwiftSourceDir '.build\distribution-resource-probe'
    New-Item -ItemType Directory -Path $probeRoot -Force | Out-Null
    $probeExe = Join-Path $probeRoot 'dictionary-resource-probe.exe'
    Copy-Item $runnerExe $probeExe -Force
    Copy-Item (Join-Path $releaseDir 'azookey-server.dll') $probeRoot -Force
    $resourceName = 'azookey-server_azookey-server.resources'
    $probeResources = Join-Path $probeRoot $resourceName
    if (Test-Path $probeResources) { Remove-Item $probeResources -Recurse -Force }
    Copy-Item (Join-Path $releaseDir $resourceName) $probeResources -Recurse -Force
    Push-Location $env:TEMP
    try {
      & $probeExe --testing-library swift-testing --filter englishDictionaryResourceValidationAndDefaults
      if ($LASTEXITCODE -ne 0) { throw 'Distribution-layout resource probe failed' }
      Move-Item $probeResources ($probeResources + '-held')
      $env:AZOOKEY_RESOURCE_MISSING_PROBE = '1'
      try {
        & $probeExe --testing-library swift-testing --filter englishDictionaryMissingResourceFailsWithoutCrash
        if ($LASTEXITCODE -ne 0) { throw 'Missing-resource graceful failure probe failed' }
      } finally {
        Remove-Item Env:AZOOKEY_RESOURCE_MISSING_PROBE -ErrorAction SilentlyContinue
        Move-Item ($probeResources + '-held') $probeResources
      }
      Write-Host 'ENGLISH_RESOURCE_DISTRIBUTION_PROBE succeeded present_and_missing different_cwd'
      $script:englishResourceProbeCompleted = $true
    } finally { Pop-Location }
  }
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

if (![string]::IsNullOrWhiteSpace($SwiftVendorTarPath) -and (Test-Path $SwiftVendorTarPath)) {
  $vendorRoot = Join-Path $SourceDir "vendor"
  if (Test-Path $vendorRoot) {
    Remove-Item -Path $vendorRoot -Recurse -Force
  }
  New-Item -Path $vendorRoot -ItemType Directory -Force | Out-Null
  tar -xzf $SwiftVendorTarPath -C $vendorRoot
  if ($LASTEXITCODE -ne 0) { throw "Swift vendor archive extraction failed with exit code $LASTEXITCODE" }

  node (Join-Path $SourceDir 'scripts/prepare-learning-converter.mjs') (Join-Path $vendorRoot 'AzooKeyKanaKanjiConverter')
  if ($LASTEXITCODE -ne 0) { throw "Learning converter preparation failed: $LASTEXITCODE" }
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
  throw "cargo command not found"
}

$deferServerTests = $CargoTestPackage -eq 'azookey-server' -and $SwiftTestFilter -ne 'skip' -and ![string]::IsNullOrWhiteSpace($SwiftTestFilter)
if ($deferServerTests) {
  Write-Host 'deferring server tests until the current Swift import library is built'
} elseif (![string]::IsNullOrWhiteSpace($CargoTestFilter) -and $CargoTestFilter -ne "skip") {
  Write-Host "running cargo test -p $CargoTestPackage $CargoTestFilter -- --nocapture"
  cargo test -p $CargoTestPackage $CargoTestFilter -- --nocapture
  if ($LASTEXITCODE -ne 0) {
    throw "cargo test failed with exit code $LASTEXITCODE"
  }
} else {
  Write-Host "skipping cargo test"
}

if (![string]::IsNullOrWhiteSpace($SwiftTestFilter) -and $SwiftTestFilter -ne "skip") {
  Initialize-SwiftTestEnvironment
  $swiftSourceDir = Join-Path $SourceDir "server-swift"
  Set-Location $swiftSourceDir
  # Build separately and use the explicit Windows runner once. A real test
  # failure must not be retried as though it were an .xctest launch problem.
  Write-Host "building Swift test bundle release jobs=$SwiftTestJobs"
  swift build --build-tests -c release --jobs $SwiftTestJobs --verbose -Xswiftc -enable-testing -Xcc -D_CRT_USE_C_COMPLEX_H
  if ($LASTEXITCODE -ne 0) { throw "Swift test compilation failed: $LASTEXITCODE" }
  $env:AZOOKEY_DICTIONARY_MODEL_OUTPUT = Join-Path $SourceDir 'dictionary-model-switch.json'
  if ($SwiftTestFilter -eq 'rightContextEvaluation') {
    $model = Join-Path $SourceDir 'zenz-v3.2-small.gguf'
    & curl.exe --fail --location --connect-timeout 15 --max-time 120 --output $model 'https://huggingface.co/Miwa-Keita/zenz-v3.2-small-gguf/resolve/c67e03e07d215c869f591b274c1631170d3e11fe/ggml-model-Q5_K_M.gguf'
    if ($LASTEXITCODE -ne 0) { throw "v3.2-small download failed: $LASTEXITCODE" }
    $hash = (Get-FileHash -LiteralPath $model -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($hash -ne '29c223d4c23327b80fd13ebb5ab2555057a46317997d5da391584ffbef0db673') { throw 'v3.2-small SHA256 mismatch' }
    Write-Host "RIGHT_CONTEXT_MODEL revision=c67e03e07d215c869f591b274c1631170d3e11fe sha256=$hash"
    $savedModel = $env:AZOOKEY_ZENZAI_TEST_MODEL
    try {
      $env:AZOOKEY_ZENZAI_TEST_MODEL = $model
      foreach ($run in @(0, 1)) {
        $env:AZOOKEY_ZENZ_RIGHT_EVALUATION_OUTPUT = Join-Path $SourceDir "right-context-$run.json"
        $env:AZOOKEY_ZENZ_RIGHT_EVALUATION_REVERSE = [string]$run
        Invoke-SwiftPackageTests -SwiftSourceDir $swiftSourceDir -TestFilter 'rightContext' -Iterations 1
        if (!(Test-Path -LiteralPath $env:AZOOKEY_ZENZ_RIGHT_EVALUATION_OUTPUT)) { throw 'Missing right-context evidence' }
        Write-Host ('RIGHT_CONTEXT_EVALUATION ' + [IO.File]::ReadAllText($env:AZOOKEY_ZENZ_RIGHT_EVALUATION_OUTPUT))
      }
    } finally {
      $env:AZOOKEY_ZENZAI_TEST_MODEL = $savedModel
      Remove-Item Env:AZOOKEY_ZENZ_RIGHT_EVALUATION_OUTPUT -ErrorAction SilentlyContinue
      Remove-Item Env:AZOOKEY_ZENZ_RIGHT_EVALUATION_REVERSE -ErrorAction SilentlyContinue
    }
    if ($SingleDictionary -eq '0') {
      Invoke-SwiftPackageTests -SwiftSourceDir $swiftSourceDir -TestFilter 'all' -Iterations 1
    } else {
      Write-Host 'Full Swift suite requires all four dictionary variants; run separately without SWIFT_TEST_SINGLE_DICTIONARY=1'
    }
  } elseif ($SwiftTestFilter -eq 'zenzModelEvaluation') {
    # Opt-in research only: keep distribution URLs/runtime unchanged. Every
    # measurement launches a fresh process, in forward then reverse order.
    $models = @(
      @('v3.5-xsmall', 'zenz-v3.5-xsmall-gguf', '3f1dd14ab8e172e9be09ed02b9772678b9b5705a', '47267b1158ef284d6b1229afd96c66ac6e1c520c41f73219792c49c9381df64b'),
      @('v3-small', 'zenz-v3-small-gguf', 'd48369e21adb9f49903eb7c54be1a1d9723eb805', '501f605d088f5b988791a00ae19ed46985ed7c48144f364b2f3f1f951c9b2083'),
      @('v3.2-small', 'zenz-v3.2-small-gguf', 'c67e03e07d215c869f591b274c1631170d3e11fe', '29c223d4c23327b80fd13ebb5ab2555057a46317997d5da391584ffbef0db673'),
      @('v3.2-xsmall', 'zenz-v3.2-xsmall-gguf', '4f5423f0fad41a73b1242eb96fe5c12ae4fdca83', '00c64b3d318045a708d0cad5434faccab10f5481a49e6362864551fd0995fa58')
    )
    $savedModel = $env:AZOOKEY_ZENZAI_TEST_MODEL
    try {
      foreach ($model in $models) {
        $path = Join-Path $SourceDir ($model[0] + '.gguf')
        Write-Host "preparing Zenz evaluation model $($model[0]) revision=$($model[2])"
        if ($model[0] -eq 'v3.5-xsmall') {
          $bundled = if ($savedModel) { $savedModel } else { Copy-ZenzCpuModel -CacheRoot $cacheRoot -SourceDir $SourceDir }
          Copy-Item -LiteralPath $bundled -Destination $path
        } else {
          & curl.exe --fail --location --connect-timeout 15 --max-time 120 --output $path "https://huggingface.co/Miwa-Keita/$($model[1])/resolve/$($model[2])/ggml-model-Q5_K_M.gguf"
          if ($LASTEXITCODE -ne 0) { throw "Zenz model download failed: $LASTEXITCODE" }
        }
        $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($hash -ne $model[3]) { throw "Zenz model SHA256 mismatch: $($model[0])" }
        Write-Host "ZENZ_MODEL_ID name=$($model[0]) revision=$($model[2]) sha256=$hash bytes=$((Get-Item -LiteralPath $path).Length)"
      }
      $run = 0
      foreach ($index in @(0, 1, 2, 3, 3, 2, 1, 0)) {
        $env:AZOOKEY_ZENZAI_TEST_MODEL = Join-Path $SourceDir ($models[$index][0] + '.gguf')
        $env:AZOOKEY_ZENZ_EVALUATION_OUTPUT = Join-Path $SourceDir "zenz-evaluation-$run.json"
        Invoke-SwiftPackageTests -SwiftSourceDir $swiftSourceDir -TestFilter $SwiftTestFilter -Iterations 1
        if (!(Test-Path -LiteralPath $env:AZOOKEY_ZENZ_EVALUATION_OUTPUT)) { throw 'Missing Zenz evaluation evidence' }
        Write-Host ('ZENZ_MODEL_EVALUATION ' + [IO.File]::ReadAllText($env:AZOOKEY_ZENZ_EVALUATION_OUTPUT))
        $run++
      }
    } finally {
      $env:AZOOKEY_ZENZAI_TEST_MODEL = $savedModel
      Remove-Item Env:AZOOKEY_ZENZ_EVALUATION_OUTPUT -ErrorAction SilentlyContinue
    }
  } elseif ($SwiftTestFilter -eq 'zenzBackendABEvaluation') {
    # Paired A/B real-input evaluation comparing llama_cpu_avx2 vs ZenzInfer (4T & 2T)
    # on both v3.5-xsmall and v3.2-small in fresh isolated processes (forward then reverse order).
    $models = @(
      @('v3.5-xsmall', 'zenz-v3.5-xsmall-gguf', '3f1dd14ab8e172e9be09ed02b9772678b9b5705a', '47267b1158ef284d6b1229afd96c66ac6e1c520c41f73219792c49c9381df64b'),
      @('v3.2-small', 'zenz-v3.2-small-gguf', 'c67e03e07d215c869f591b274c1631170d3e11fe', '29c223d4c23327b80fd13ebb5ab2555057a46317997d5da391584ffbef0db673')
    )
    $savedModel = $env:AZOOKEY_ZENZAI_TEST_MODEL
    $savedEngine = $env:AZOOKEY_ZENZ_ENGINE
    $savedThreads = $env:AZOOKEY_ZENZINFER_THREADS
    try {
      foreach ($model in $models) {
        $path = Join-Path $SourceDir ($model[0] + '.gguf')
        if ($model[0] -eq 'v3.5-xsmall') {
          $bundled = if ($savedModel) { $savedModel } else { Copy-ZenzCpuModel -CacheRoot $cacheRoot -SourceDir $SourceDir }
          Copy-Item -LiteralPath $bundled -Destination $path -Force
        } else {
          & curl.exe --fail --location --connect-timeout 15 --max-time 120 --output $path "https://huggingface.co/Miwa-Keita/$($model[1])/resolve/$($model[2])/ggml-model-Q5_K_M.gguf"
          if ($LASTEXITCODE -ne 0) { throw "Zenz model download failed: $LASTEXITCODE" }
        }
        $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($hash -ne $model[3]) { throw "Zenz model SHA256 mismatch: $($model[0])" }
        Write-Host "ZENZ_AB_MODEL name=$($model[0]) sha256=$hash"
      }
      # First verify parity test explicitly with both zenzinfer and llama on v3.5-xsmall.
      $env:AZOOKEY_ZENZAI_TEST_MODEL = Join-Path $SourceDir 'v3.5-xsmall.gguf'
      foreach ($eng in @('zenzinfer', 'llama')) {
        $env:AZOOKEY_ZENZ_ENGINE = $eng
        Remove-Item Env:AZOOKEY_ZENZINFER_THREADS -ErrorAction SilentlyContinue
        Invoke-SwiftPackageTests -SwiftSourceDir $swiftSourceDir -TestFilter 'zenzInferParityAndIndependentConverters' -Iterations 1
      }
      # Run A/B arms: (model, engine, threads_override, label) in forward then reverse order.
      $arms = @(
        @('v3.5-xsmall', 'llama', '', 'v3.5-xsmall_llama'),
        @('v3.5-xsmall', 'zenzinfer', '4', 'v3.5-xsmall_zenzinfer_t4'),
        @('v3.5-xsmall', 'zenzinfer', '2', 'v3.5-xsmall_zenzinfer_t2'),
        @('v3.2-small', 'llama', '', 'v3.2-small_llama'),
        @('v3.2-small', 'zenzinfer', '4', 'v3.2-small_zenzinfer_t4')
      )
      $order = @(0, 1, 2, 3, 4, 4, 3, 2, 1, 0)
      $run = 0
      foreach ($idx in $order) {
        $arm = $arms[$idx]
        $env:AZOOKEY_ZENZAI_TEST_MODEL = Join-Path $SourceDir ($arm[0] + '.gguf')
        $env:AZOOKEY_ZENZ_ENGINE = $arm[1]
        if ($arm[2] -ne '') {
          $env:AZOOKEY_ZENZINFER_THREADS = $arm[2]
        } else {
          Remove-Item Env:AZOOKEY_ZENZINFER_THREADS -ErrorAction SilentlyContinue
        }
        $outFile = Join-Path $SourceDir "zenz-ab-$run-$($arm[3]).json"
        $env:AZOOKEY_ZENZ_EVALUATION_OUTPUT = $outFile
        Invoke-SwiftPackageTests -SwiftSourceDir $swiftSourceDir -TestFilter 'zenzModelEvaluation' -Iterations 1
        if (!(Test-Path -LiteralPath $outFile)) { throw "Missing A/B evaluation output: $outFile" }
        Write-Host ("ZENZ_AB_EVALUATION arm=$($arm[3]) run=$run " + [IO.File]::ReadAllText($outFile))
        $run++
      }
    } finally {
      $env:AZOOKEY_ZENZAI_TEST_MODEL = $savedModel
      if ($null -eq $savedEngine) { Remove-Item Env:AZOOKEY_ZENZ_ENGINE -ErrorAction SilentlyContinue } else { $env:AZOOKEY_ZENZ_ENGINE = $savedEngine }
      if ($null -eq $savedThreads) { Remove-Item Env:AZOOKEY_ZENZINFER_THREADS -ErrorAction SilentlyContinue } else { $env:AZOOKEY_ZENZINFER_THREADS = $savedThreads }
      Remove-Item Env:AZOOKEY_ZENZ_EVALUATION_OUTPUT -ErrorAction SilentlyContinue
    }
  } else {
    Invoke-SwiftPackageTests -SwiftSourceDir $swiftSourceDir -TestFilter $SwiftTestFilter -Iterations $SwiftTestIterations
  }
  if (Test-Path $env:AZOOKEY_DICTIONARY_MODEL_OUTPUT) {
    Write-Host ('ENGLISH_DICTIONARY_MODEL_SWITCH_JSON ' + [IO.File]::ReadAllText($env:AZOOKEY_DICTIONARY_MODEL_OUTPUT))
  }
  Remove-Item Env:AZOOKEY_DICTIONARY_MODEL_OUTPUT -ErrorAction SilentlyContinue
  if ($SwiftTestFilter -match 'englishDictionary') {
    if (!$script:englishResourceProbeCompleted) {
      Invoke-SwiftPackageTests -SwiftSourceDir $swiftSourceDir -TestFilter 'englishDictionaryResourceValidationAndDefaults' -Iterations 1
    }
    if ($SwiftTestFilter -ne 'englishDictionaryResourceValidationAndDefaults') {
    try {
      $benchmarkIndex = 0
      foreach ($mode in @('base', 'kana', 'spelling', 'both', 'both', 'spelling', 'kana', 'base')) {
        $env:AZOOKEY_DICTIONARY_BENCHMARK_MODE = $mode
        $env:AZOOKEY_DICTIONARY_BENCHMARK_OUTPUT = Join-Path $SourceDir "dictionary-performance-$benchmarkIndex-$mode.json"
        Invoke-SwiftPackageTests -SwiftSourceDir $swiftSourceDir -TestFilter 'englishDictionaryPerformance' -Iterations 1
        if (!(Test-Path $env:AZOOKEY_DICTIONARY_BENCHMARK_OUTPUT)) { throw "Missing benchmark evidence: $mode" }
        Write-Host ('ENGLISH_DICTIONARY_PERFORMANCE ' + [IO.File]::ReadAllText($env:AZOOKEY_DICTIONARY_BENCHMARK_OUTPUT))
        $benchmarkIndex++
      }
    } finally {
      Remove-Item Env:AZOOKEY_DICTIONARY_BENCHMARK_MODE -ErrorAction SilentlyContinue
      Remove-Item Env:AZOOKEY_DICTIONARY_BENCHMARK_OUTPUT -ErrorAction SilentlyContinue
    }
    }
  }
  if ($deferServerTests -and $CargoTestFilter -ne 'skip') {
    $releaseDir = Join-Path $swiftSourceDir '.build\x86_64-unknown-windows-msvc\release'
    $serverLinkDir = Join-Path $SourceDir 'crates\server\target'
    New-Item -ItemType Directory -Path $serverLinkDir -Force | Out-Null
    Copy-Item (Join-Path $releaseDir 'azookey-server.lib') $serverLinkDir -Force
    Set-Location $SourceDir
    if ($CargoTestFilter -eq 'dictionary_settings_rpc') {
      if (!$env:AZOOKEY_ZENZAI_TEST_MODEL) { throw 'The dictionary RPC probe requires SWIFT_TEST_REAL_ZENZAI=1' }
      $runtime = Join-Path $SourceDir 'target\debug'
      New-Item -ItemType Directory -Path $runtime -Force | Out-Null
      foreach ($name in @('Dictionary', 'azookey-server_azookey-server.resources')) {
        $destination = Join-Path $runtime $name
        if (Test-Path $destination) { Remove-Item $destination -Recurse -Force }
        $source = if ($name -eq 'Dictionary') { Join-Path $SourceDir 'target\azookey-english-dictionary\Dictionary' } else { Join-Path $releaseDir $name }
        Copy-Item -LiteralPath $source -Destination $runtime -Recurse -Force
      }
      Copy-Item (Join-Path $releaseDir 'azookey-server.dll') $runtime -Force
      Copy-Item -LiteralPath $env:AZOOKEY_ZENZAI_TEST_MODEL -Destination (Join-Path $runtime 'zenz.gguf') -Force
      cargo test -p azookey-server --test dictionary_settings_rpc --no-run
      if ($LASTEXITCODE -ne 0) { throw "RPC fixture compilation failed: $LASTEXITCODE" }
      $probe = @(Get-ChildItem (Join-Path $runtime 'deps') -Filter 'dictionary_settings_rpc-*.exe' -File)
      if ($probe.Count -ne 1) { throw 'Expected exactly one owned RPC test executable' }
      # The production pipe intentionally denies network-logon tokens (SSH).
      # The controller runs this prepared fixture through its normal interactive
      # interface while retaining the same single-owner disposable VM lifecycle.
      $probeScript = Join-Path $SourceDir 'dictionary-rpc-interactive.ps1'
      $pathLiteral = $env:Path.Replace("'", "''")
      $exeLiteral = $probe[0].FullName.Replace("'", "''")
      $content = "`$ErrorActionPreference='Stop'`r`n`$env:Path='$pathLiteral'`r`n& '$exeLiteral' --ignored --nocapture`r`nif (`$LASTEXITCODE -ne 0) { exit `$LASTEXITCODE }`r`n"
      [IO.File]::WriteAllText($probeScript, $content, [Text.UTF8Encoding]::new($true))
      Write-Host "[vm-client-test] interactive_probe_ready=$probeScript"
    } else {
      cargo test -p $CargoTestPackage $CargoTestFilter -- --nocapture
    }
    if ($LASTEXITCODE -ne 0) { throw "deferred server tests failed: $LASTEXITCODE" }
  }
} else {
  Write-Host "skipping swift test"
}
} finally {
  [void][VmClientTestAwake]::SetThreadExecutionState([uint32]2147483648)
}
