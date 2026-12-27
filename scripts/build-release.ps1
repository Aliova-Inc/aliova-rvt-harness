[CmdletBinding()]
param(
    [switch]$SkipTests,
    [switch]$Sign,
    [string]$SignEndpoint,
    [string]$SignAccount,
    [string]$SignProfile,
    [string]$SignScript
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Split-Path -Parent $PSScriptRoot).TrimEnd('\', '/')
$DotnetDir = Join-Path $RepoRoot "dotnet"
$StagingDir = Join-Path $RepoRoot "dist\staging"
$PayloadDir = Join-Path $RepoRoot "crates\rvt-cli\payloads"
$DistDir = Join-Path $RepoRoot "dist"
$ResolvedSignScript = if ($SignScript) { $SignScript } else { Join-Path $PSScriptRoot "sign.ps1" }

if ($Sign -and -not (Test-Path -LiteralPath $ResolvedSignScript -PathType Leaf)) {
    throw "Signing script not found at '$ResolvedSignScript'. Omit -Sign for an unsigned build, or pass -SignScript."
}

$RevitYears = @("2020", "2021", "2022", "2023", "2024", "2025", "2026", "2027")

$DotnetPathMapArg = "-p:PathMap=$RepoRoot=/_/"

Write-Host "=== 1. Building rvtc compile server (net48) ===" -ForegroundColor Cyan
dotnet build (Join-Path $DotnetDir "src\RvtCompiler\RvtCompiler.csproj") -c Release -p:ContinuousIntegrationBuild=true $DotnetPathMapArg
if ($LASTEXITCODE -ne 0) { throw "RvtCompiler build failed" }

Write-Host "=== 2. Building RvtHost add-in for Revit $($RevitYears -join ', ') ===" -ForegroundColor Cyan
foreach ($yr in $RevitYears) {
    dotnet build (Join-Path $DotnetDir "src\RvtHost\RvtHost.csproj") -c Release -p:RevitYear=$yr -p:ContinuousIntegrationBuild=true $DotnetPathMapArg
    if ($LASTEXITCODE -ne 0) { throw "RvtHost build failed for Revit $yr" }
}

if (-not $SkipTests -and (Test-Path -LiteralPath (Join-Path $DotnetDir "tests"))) {
    Write-Host "=== 3. Running .NET 4.8 and .NET 10 runtime tests ===" -ForegroundColor Cyan
    dotnet build (Join-Path $DotnetDir "tests\RvtRuntime.Tests.Net48\RvtRuntime.Tests.Net48.csproj") -c Release
    if ($LASTEXITCODE -ne 0) { throw "Net48 test build failed" }
    & (Join-Path $DotnetDir "tests\RvtRuntime.Tests.Net48\bin\Release\net48\RvtRuntime.Tests.Net48.exe")
    if ($LASTEXITCODE -ne 0) { throw "Net48 runtime tests failed" }

    dotnet build (Join-Path $DotnetDir "tests\RvtRuntime.Tests.Net10\RvtRuntime.Tests.Net10.csproj") -c Release
    if ($LASTEXITCODE -ne 0) { throw "Net10 test build failed" }
    & (Join-Path $DotnetDir "tests\RvtRuntime.Tests.Net10\bin\Release\net10.0\RvtRuntime.Tests.Net10.exe")
    if ($LASTEXITCODE -ne 0) { throw "Net10 runtime tests failed" }
}

Write-Host "=== 4. Packaging payloads into rvt-payloads.zip ===" -ForegroundColor Cyan
if (Test-Path $StagingDir) { Remove-Item -Recurse -Force $StagingDir }
New-Item -ItemType Directory -Force -Path (Join-Path $StagingDir "compiler") | Out-Null
Copy-Item -Recurse -Force (Join-Path $DotnetDir "src\RvtCompiler\bin\Release\net48\*") (Join-Path $StagingDir "compiler\")

foreach ($yr in $RevitYears) {
    $yrDst = Join-Path $StagingDir "addin\$yr"
    New-Item -ItemType Directory -Force -Path $yrDst | Out-Null
    Copy-Item -Recurse -Force (Join-Path $DotnetDir "src\RvtHost\bin\Release\revit$yr\*") $yrDst
}

if ($Sign) {
    Write-Host "=== 4b. Authenticode-signing all unsigned staged EXE/DLL payloads (Smart App Control + Revit) ===" -ForegroundColor Cyan
    $signParams = @{}
    if ($SignEndpoint) { $signParams['Endpoint'] = $SignEndpoint }
    if ($SignAccount) { $signParams['Account'] = $SignAccount }
    if ($SignProfile) { $signParams['CertificateProfile'] = $SignProfile }

    $payloadFilesToSign = [System.Collections.Generic.List[string]]::new()
    Get-ChildItem -LiteralPath $StagingDir -Recurse -File |
        Where-Object { $_.Extension -in @('.dll', '.exe') } |
        Sort-Object FullName |
        ForEach-Object {
            $sig = Get-AuthenticodeSignature -LiteralPath $_.FullName
            if ($sig.Status -ne 'Valid') {
                $payloadFilesToSign.Add($_.FullName)
            }
        }
    if ($payloadFilesToSign.Count -gt 0) {
        & $ResolvedSignScript -Path $payloadFilesToSign -Description "rvt-harness Host & Compiler" @signParams
    }
}

New-Item -ItemType Directory -Force -Path $PayloadDir | Out-Null
$ZipPath = Join-Path $PayloadDir "rvt-payloads.zip"
if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
Compress-Archive -Path (Join-Path $StagingDir "*") -DestinationPath $ZipPath -CompressionLevel Optimal

Write-Host "=== 5. Building single-binary release rvt.exe (with embedded payloads) ===" -ForegroundColor Cyan
Push-Location $RepoRoot
try {
    if (-not $SkipTests) {
        cargo test --workspace
        if ($LASTEXITCODE -ne 0) { throw "Cargo workspace tests failed" }
    }
    $prevEncodedRustflags = $env:CARGO_ENCODED_RUSTFLAGS
    $prevRustflags = $env:RUSTFLAGS
    try {
        $sep = [string][char]0x1f
        $flags = [System.Collections.Generic.List[string]]::new()
        if ($prevEncodedRustflags) {
            foreach ($f in ($prevEncodedRustflags -split $sep)) {
                if ($f) { $flags.Add($f) }
            }
        } elseif ($prevRustflags) {
            foreach ($f in ($prevRustflags -split '\s+')) {
                if ($f) { $flags.Add($f) }
            }
        }
        if ($env:USERPROFILE) {
            $flags.Add("--remap-path-prefix=$($env:USERPROFILE.TrimEnd('\', '/'))=/_user")
        }
        $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } elseif ($env:USERPROFILE) { Join-Path $env:USERPROFILE ".cargo" } else { $null }
        if ($cargoHome) {
            $flags.Add("--remap-path-prefix=$($cargoHome.TrimEnd('\', '/'))=/_cargo")
        }
        $flags.Add("--remap-path-prefix=$RepoRoot=/_")
        $env:CARGO_ENCODED_RUSTFLAGS = [string]::Join($sep, $flags)
        cargo build --release -p rvt-cli --features bundle-payloads
        if ($LASTEXITCODE -ne 0) { throw "Cargo release build failed" }
    } finally {
        if ($null -eq $prevEncodedRustflags) {
            Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
        } else {
            $env:CARGO_ENCODED_RUSTFLAGS = $prevEncodedRustflags
        }
        if ($null -eq $prevRustflags) {
            Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
        } else {
            $env:RUSTFLAGS = $prevRustflags
        }
    }
} finally {
    Pop-Location
}

New-Item -ItemType Directory -Force -Path (Join-Path $DistDir "skill") | Out-Null
Copy-Item -Force (Join-Path $RepoRoot "target\release\rvt.exe") (Join-Path $DistDir "skill\rvt.exe")
Copy-Item -Force (Join-Path $RepoRoot "skill\SKILL.md") (Join-Path $DistDir "skill\SKILL.md")

if ($Sign) {
    Write-Host "=== 6. Authenticode-signing dist\skill\rvt.exe ===" -ForegroundColor Cyan
    $signParams = @{}
    if ($SignEndpoint) { $signParams['Endpoint'] = $SignEndpoint }
    if ($SignAccount) { $signParams['Account'] = $SignAccount }
    if ($SignProfile) { $signParams['CertificateProfile'] = $SignProfile }
    & $ResolvedSignScript -Path (Join-Path $DistDir "skill\rvt.exe") -Description "rvt - Revit Agent Harness CLI" @signParams
}

$sizeMb = [Math]::Round((Get-Item (Join-Path $DistDir "skill\rvt.exe")).Length / 1MB, 2)
Write-Host "`nRelease ready at: $DistDir\skill\ (rvt.exe = $sizeMb MB + SKILL.md)" -ForegroundColor Green
