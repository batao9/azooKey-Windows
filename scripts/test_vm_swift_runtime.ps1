param([string]$SourceScript = (Join-Path $PSScriptRoot 'vm-runtime.ps1'))
$ErrorActionPreference = 'Stop'
$source = [IO.File]::ReadAllText($SourceScript)
$tokens = $null
$parseErrors = $null
$ast = [Management.Automation.Language.Parser]::ParseInput($source, [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count) { throw 'VM runtime helper failed to parse' }
$expectedFunctionNames = @(
  'Resolve-LlamaRuntimeVariant',
  'Resolve-LlamaCpuRuntime',
  'Copy-LlamaCpuRuntimeForBuild',
  'Resolve-LlamaCpuAvx2Runtime',
  'Copy-LlamaCpuAvx2RuntimeForBuild',
  'Resolve-ZenzInferCpuRuntime',
  'Resolve-ZenzInferCpuAvx2Runtime',
  'Copy-ZenzInferRuntimeOverlay'
)
$functions = @($ast.FindAll({param($node)
  $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -in $expectedFunctionNames
}, $true))
if ($functions.Count -ne $expectedFunctionNames.Count) { throw 'Expected runtime resolver and build preparation functions' }
foreach ($function in $functions) { . ([ScriptBlock]::Create($function.Extent.Text)) }

function Assert-True([bool]$Condition, [string]$Message) {
  if (!$Condition) { throw $Message }
}
function Assert-Fails([scriptblock]$Action, [string]$Message) {
  $failed = $false
  try { & $Action | Out-Null } catch { $failed = $true }
  Assert-True $failed $Message
}

$originalTemp = $env:TEMP
$root = Join-Path $originalTemp ('azookey-swift-runtime-test-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $root | Out-Null
try {
  $env:TEMP = Join-Path $root 'downloads'
  New-Item -ItemType Directory -Path $env:TEMP | Out-Null
  $payload = Join-Path $root 'payload'
  New-Item -ItemType Directory -Path $payload | Out-Null
  foreach ($name in @('llama.lib', 'llama.dll', 'ggml.dll', 'ggml-base.dll', 'ggml-cpu.dll', 'ggml-rpc.dll', 'hc4-1d500559.txt')) {
    [IO.File]::WriteAllText((Join-Path $payload $name), ('fixture-' + $name))
  }
  $script:fixtureArchive = Join-Path $root 'complete.zip'
  Compress-Archive -Path (Join-Path $payload '*') -DestinationPath $script:fixtureArchive
  $script:requests = 0
  $script:networkFailure = $false
  function Get-FileHash {
    param([string]$LiteralPath, [string]$Algorithm = 'SHA256')
    Assert-True (Test-Path -LiteralPath $LiteralPath) 'Missing archive'
    $hash = if ($LiteralPath -like '*zenzinfer_cpu_avx2*libzenzinfer.dll') {
      '3fa0c22f638b638962297c55d658618cd68974d0e825e41b3fe2071eed58a2be'
    } elseif ($LiteralPath -like '*zenzinfer_cpu*libzenzinfer.dll') {
      '259244157770c4ed459b15b5f3c1ff3e7e767122c984b6d6fc5eac298a15a70b'
    } elseif ($LiteralPath -like '*zenzinfer_cpu_avx2*') {
      'd8ecbd10ce2fa94bd17afb7f596a5f31fcc5c4c9c37de2455d3d4c0fb0a88933'
    } elseif ($LiteralPath -like '*zenzinfer_cpu*') {
      'cfb5a6dc607711ef81017ecaa510d61b7728b93176aca905476d9597d0278e98'
    } elseif ($LiteralPath -like '*llama_cpu_avx2*') {
      '1369164d42e30f548a384b782b16b22f290d9176885b7ec682c1a137bb5c7a82'
    } else {
      'f72b65ae50eda6e4c9931376d17c58afcafd20739389ebee6884d967af871edc'
    }
    return @{ Hash = $hash }
  }
  function Invoke-WebRequest {
    param([string]$Uri, [string]$OutFile)
    $script:requests++
    if ($script:networkFailure) { throw 'Controlled download failure' }
    Assert-True ($Uri.StartsWith('https://') -and $Uri.EndsWith('.zip')) 'Expected a TLS archive download'
    Copy-Item -LiteralPath $script:fixtureArchive -Destination $OutFile
  }

  $cache = Join-Path $root 'empty-cache'
  $source = Join-Path $root 'cold-source'
  $resolved = Resolve-LlamaCpuRuntime -CacheRoot $cache -SourceDir $source 6>$null
  Assert-True ($script:requests -eq 1) 'Cold cache did not fetch a runtime'
  Assert-True ($resolved.StartsWith($source)) 'Cold runtime escaped the owned source tree'
  Assert-True (Test-Path (Join-Path $resolved 'ggml.dll') -PathType Leaf) 'Full archive contents were not retained'
  Assert-True (!(Test-Path $cache)) 'Optional external cache was unexpectedly populated'

  $cached = Join-Path $cache 'llama_cpu'
  New-Item -ItemType Directory -Path $cached -Force | Out-Null
  Copy-Item -Path (Join-Path $payload '*') -Destination $cached
  $resolved = Resolve-LlamaCpuRuntime -CacheRoot $cache -SourceDir (Join-Path $root 'cache-hit-source') 6>$null
  Assert-True ($resolved -eq $cached -and $script:requests -eq 1) 'Complete cache was not reused'

  $incomplete = Join-Path $root 'incomplete-cache'
  New-Item -ItemType Directory -Path $incomplete | Out-Null
  $incompleteRuntime = Join-Path $incomplete 'llama_cpu'
  New-Item -ItemType Directory -Path $incompleteRuntime | Out-Null
  Get-ChildItem -Path $payload -File | Where-Object Name -ne 'ggml.dll' | Copy-Item -Destination $incompleteRuntime
  $sentinel = Join-Path $incomplete 'keep.txt'
  [IO.File]::WriteAllText($sentinel, 'unrelated fixture')
  $resolved = Resolve-LlamaCpuRuntime -CacheRoot $incomplete -SourceDir (Join-Path $root 'fallback-source') 6>$null
  Assert-True ($script:requests -eq 2 -and (Test-Path $sentinel)) 'Fallback changed unrelated cache data'
  Assert-True (!(Test-Path (Join-Path $incompleteRuntime 'ggml.dll'))) 'Partial external cache was modified'

  $sourceHit = Join-Path $root 'source-runtime-hit'
  $sourceRuntime = Join-Path $sourceHit 'llama_cpu'
  New-Item -ItemType Directory -Path $sourceRuntime -Force | Out-Null
  Copy-Item -Path (Join-Path $payload '*') -Destination $sourceRuntime
  $resolved = Resolve-LlamaCpuRuntime -CacheRoot $incomplete -SourceDir $sourceHit 6>$null
  Assert-True ($resolved -eq $sourceRuntime -and $script:requests -eq 2) 'Complete source runtime was not reused'

  $buildSource = Join-Path $root 'build-source'
  $prepared = Copy-LlamaCpuRuntimeForBuild -CacheRoot $incomplete -SourceDir $buildSource 6>$null
  Assert-True ($prepared -eq (Join-Path $buildSource 'llama_cpu')) 'Build runtime was not placed in the packaging tree'
  foreach ($name in @('llama.lib', 'llama.dll', 'ggml.dll', 'ggml-base.dll', 'ggml-cpu.dll', 'ggml-rpc.dll', 'hc4-1d500559.txt')) {
    Assert-True (Test-Path (Join-Path $prepared $name) -PathType Leaf) ('Packaged runtime missing ' + $name)
  }
  Assert-True (!(Test-Path (Join-Path $incompleteRuntime 'ggml.dll'))) 'Build modified the external partial cache'

  $preparedAvx2 = Copy-LlamaCpuAvx2RuntimeForBuild -CacheRoot $incomplete -SourceDir $buildSource 6>$null
  Assert-True ($preparedAvx2 -eq (Join-Path $buildSource 'llama_cpu_avx2')) 'AVX2 build runtime was not placed in the packaging tree'
  foreach ($name in @('llama.dll', 'ggml.dll', 'ggml-base.dll', 'ggml-cpu.dll', 'ggml-rpc.dll')) {
    Assert-True (Test-Path (Join-Path $preparedAvx2 $name) -PathType Leaf) ('Packaged AVX2 runtime missing ' + $name)
  }
  Assert-True (!(Test-Path (Join-Path $preparedAvx2 'llama.lib'))) 'AVX2 packaging tree unexpectedly copied linker import library'

  $script:networkFailure = $true
  $failureSource = Join-Path $root 'network-failure-source'
  Assert-Fails { Resolve-LlamaCpuRuntime -CacheRoot $incomplete -SourceDir $failureSource 6>$null } 'Download failure was swallowed'
  Assert-True (@(Get-ChildItem -Path $failureSource -Filter '.llama_cpu-*').Count -eq 0) 'Failed download left a published runtime'
  $script:networkFailure = $false

  $brokenPayload = Join-Path $root 'broken-payload'
  New-Item -ItemType Directory -Path $brokenPayload | Out-Null
  Get-ChildItem -Path $payload -File | Where-Object Name -ne 'ggml.dll' | Copy-Item -Destination $brokenPayload
  $script:fixtureArchive = Join-Path $root 'broken.zip'
  Compress-Archive -Path (Join-Path $brokenPayload '*') -DestinationPath $script:fixtureArchive
  $brokenSource = Join-Path $root 'broken-source'
  Assert-Fails { Resolve-LlamaCpuRuntime -CacheRoot $incomplete -SourceDir $brokenSource 6>$null } 'Incomplete archive was accepted'
  Assert-True (@(Get-ChildItem -Path $brokenSource -Filter '.llama_cpu-*').Count -eq 0) 'Incomplete extraction was retained'
  Assert-True (@(Get-ChildItem -Path $env:TEMP).Count -eq 0) 'Owned download archives were not cleaned up'

  $zenzPayload = Join-Path $root 'zenz-payload'
  New-Item -ItemType Directory -Path $zenzPayload | Out-Null
  foreach ($name in @('libzenzinfer.dll', 'zenzinfer-azookey-1cc9ad34.txt')) {
    [IO.File]::WriteAllText((Join-Path $zenzPayload $name), ('fixture-' + $name))
  }
  $script:fixtureArchive = Join-Path $root 'zenzinfer.zip'
  Compress-Archive -Path (Join-Path $zenzPayload '*') -DestinationPath $script:fixtureArchive

  $overlayTarget = Join-Path $root 'overlay-target'
  New-Item -ItemType Directory -Path $overlayTarget -Force | Out-Null
  $staleDll = Join-Path $overlayTarget 'libzenzinfer.dll'
  [IO.File]::WriteAllText($staleDll, 'stale-dll')
  $script:networkFailure = $true
  Assert-Fails { Copy-ZenzInferRuntimeOverlay -CacheRoot $incomplete -SourceDir (Join-Path $root 'no-overlay-source') -TargetDir $overlayTarget -Variant 'avx2' 6>$null } 'Failed ZenzInfer download was swallowed'
  Assert-True (!(Test-Path -LiteralPath $staleDll)) 'Failed ZenzInfer overlay did not clear stale DLL'
  $script:networkFailure = $false

  $overlayResult = Copy-ZenzInferRuntimeOverlay -CacheRoot $incomplete -SourceDir (Join-Path $root 'zenz-download-source') -TargetDir $overlayTarget -Variant 'avx2' 6>$null
  Assert-True ($overlayResult -eq $staleDll -and (Test-Path -LiteralPath $staleDll -PathType Leaf)) 'ZenzInfer overlay did not install verified DLL'

  @{task_status='succeeded'; cases=10; downloads_mocked=$true; network_requests=0} | ConvertTo-Json -Compress
} finally {
  $env:TEMP = $originalTemp
  Remove-Item -LiteralPath $root -Recurse -Force
}
