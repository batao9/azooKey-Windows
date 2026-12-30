# Shared by build and Swift-test preparation. No work runs while dot-sourcing.
function Copy-ZenzCpuModel {
  param([string]$CacheRoot, [string]$SourceDir)
  $model = Join-Path $SourceDir 'zenz.gguf'
  $cached = Join-Path $CacheRoot 'zenz-v3.5-xsmall-Q8_0.gguf'
  if (Test-Path -LiteralPath $cached -PathType Leaf) {
    Copy-Item -LiteralPath $cached -Destination $model -Force
  } else {
    & curl.exe --fail --location --max-time 180 --output $model 'https://huggingface.co/Miwa-Keita/zenz-v3.5-xsmall-gguf/resolve/3f1dd14ab8e172e9be09ed02b9772678b9b5705a/ggml-model-Q8_0.gguf'
    if ($LASTEXITCODE) { throw "Failed to download Zenz" }
  }
  if ((Get-FileHash -LiteralPath $model).Hash -ne '47267b1158ef284d6b1229afd96c66ac6e1c520c41f73219792c49c9381df64b') {
    throw "Invalid Zenz v3.5-xsmall model"
  }
  return $model
}

function Resolve-LlamaRuntimeVariant {
  param(
    [string]$CacheRoot,
    [string]$SourceDir,
    [string]$FolderName,
    [string]$DownloadUrl,
    [string]$ExpectedHash,
    [string[]]$RequiredFiles
  )
  $ErrorActionPreference = 'Stop'

  foreach ($candidate in @((Join-Path $CacheRoot $FolderName), (Join-Path $SourceDir $FolderName))) {
    $missing = @($RequiredFiles | Where-Object { !(Test-Path (Join-Path $candidate $_) -PathType Leaf) })
    if ($missing.Count -eq 0) { return $candidate }
  }

  # Download into this run's source tree, never an external clone/cache.
  New-Item -Path $SourceDir -ItemType Directory -Force | Out-Null
  $token = [guid]::NewGuid().ToString('N')
  $archive = Join-Path $env:TEMP ("azookey-" + $FolderName + "-" + $token + ".zip")
  $runtime = Join-Path $SourceDir ("." + $FolderName + "-" + $token)
  $complete = $false
  try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -Uri $DownloadUrl -OutFile $archive | Out-Null
    if ((Get-FileHash -LiteralPath $archive).Hash -ne $ExpectedHash) { throw "Invalid $FolderName archive" }
    Expand-Archive -Path $archive -DestinationPath $runtime -Force
    foreach ($file in $RequiredFiles) {
      if (!(Test-Path (Join-Path $runtime $file) -PathType Leaf)) {
        throw "Downloaded $FolderName runtime is missing $file"
      }
    }
    $complete = $true
    return $runtime
  } finally {
    if (Test-Path $archive) { Remove-Item -LiteralPath $archive -Force }
    if (!$complete -and (Test-Path $runtime)) { Remove-Item -LiteralPath $runtime -Recurse -Force }
  }
}

function Resolve-LlamaCpuRuntime {
  param([string]$CacheRoot, [string]$SourceDir)
  # DLL/linker files in the pinned HC4 CPU archive. Keep the list in sync with
  # the asset: a lib/DLL pair can hide a partially extracted backend.
  $requiredFiles = @("llama.lib", "llama.dll", "ggml.dll", "ggml-base.dll", "ggml-cpu.dll", "ggml-rpc.dll", "hc4-1d500559.txt")
  return Resolve-LlamaRuntimeVariant `
    -CacheRoot $CacheRoot `
    -SourceDir $SourceDir `
    -FolderName "llama_cpu" `
    -ExpectedHash 'f72b65ae50eda6e4c9931376d17c58afcafd20739389ebee6884d967af871edc' `
    -DownloadUrl "https://github.com/batao9/llama.cpp/releases/download/hc4-1d500559/llama-hc4-win-avx-x64.zip" `
    -RequiredFiles $requiredFiles
}

function Copy-LlamaCpuRuntimeForBuild {
  param([string]$CacheRoot, [string]$SourceDir)
  $ErrorActionPreference = 'Stop'
  $runtime = Resolve-LlamaCpuRuntime -CacheRoot $CacheRoot -SourceDir $SourceDir
  $destination = Join-Path $SourceDir 'llama_cpu'
  if ($runtime -ne $destination) {
    New-Item -Path $destination -ItemType Directory -Force | Out-Null
    Copy-Item -Path (Join-Path $runtime '*') -Destination $destination -Recurse -Force
  }
  return $destination
}

function Resolve-LlamaCpuAvx2Runtime {
  param([string]$CacheRoot, [string]$SourceDir)
  $requiredFiles = @("llama.lib", "llama.dll", "ggml.dll", "ggml-base.dll", "ggml-cpu.dll", "ggml-rpc.dll", "hc4-1d500559.txt")
  return Resolve-LlamaRuntimeVariant `
    -CacheRoot $CacheRoot `
    -SourceDir $SourceDir `
    -FolderName "llama_cpu_avx2" `
    -ExpectedHash '1369164d42e30f548a384b782b16b22f290d9176885b7ec682c1a137bb5c7a82' `
    -DownloadUrl "https://github.com/batao9/llama.cpp/releases/download/hc4-1d500559/llama-hc4-win-avx2-x64.zip" `
    -RequiredFiles $requiredFiles
}

function Copy-LlamaCpuAvx2RuntimeForBuild {
  param([string]$CacheRoot, [string]$SourceDir)
  $ErrorActionPreference = 'Stop'
  $runtime = Resolve-LlamaCpuAvx2Runtime -CacheRoot $CacheRoot -SourceDir $SourceDir
  $destination = Join-Path $SourceDir 'llama_cpu_avx2'
  if ($runtime -ne $destination) {
    New-Item -Path $destination -ItemType Directory -Force | Out-Null
    Copy-Item -Path (Join-Path $runtime '*.dll') -Destination $destination -Force
  }
  return $destination
}
