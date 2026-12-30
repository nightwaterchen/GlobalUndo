param([Parameter(ValueFromRemainingArguments=$true)][string[]]$CargoArguments)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$localConfig = Join-Path $PSScriptRoot 'local-env.json'
$buildConfig = if (Test-Path -LiteralPath $localConfig) { Get-Content -LiteralPath $localConfig -Encoding UTF8 -Raw | ConvertFrom-Json } else { $null }
if (-not $env:CARGO_TARGET_DIR -and $buildConfig -and $buildConfig.TargetDirectory) { $env:CARGO_TARGET_DIR = $buildConfig.TargetDirectory }
$cargoCommand = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargoCommand) {
    $toolchainStore = if ($env:GLOBALUNDO_TOOLCHAIN_HOME) { $env:GLOBALUNDO_TOOLCHAIN_HOME } elseif ($buildConfig) { $buildConfig.ToolchainHome } else { $null }
    if (-not $toolchainStore) { throw 'Rust MSVC toolchain not found; set GLOBALUNDO_TOOLCHAIN_HOME.' }
    $cargoPath = Join-Path $toolchainStore 'cargo\bin\cargo.exe'
    if (-not (Test-Path -LiteralPath $cargoPath)) { throw "cargo.exe not found at $cargoPath" }
    $env:CARGO_HOME = Join-Path $toolchainStore 'cargo'
    $env:RUSTUP_HOME = Join-Path $toolchainStore 'rustup'
    $env:PATH = (Join-Path $env:CARGO_HOME 'bin') + ';' + $env:PATH
} else { $cargoPath = $cargoCommand.Source }
Push-Location -LiteralPath $projectRoot
try { $ErrorActionPreference = 'Continue'; & $cargoPath @CargoArguments; exit $LASTEXITCODE } finally { Pop-Location }
