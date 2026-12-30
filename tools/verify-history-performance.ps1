param(
    [Parameter(Mandatory = $true)][string]$ScratchDirectory,
    [ValidateRange(1, 20)][int]$Rounds = 3,
    [ValidatePattern('^[A-Za-z0-9][A-Za-z0-9._-]*$')][string]$Label = 'candidate'
)
$ErrorActionPreference = 'Stop'
$scratch = [IO.Path]::GetFullPath($ScratchDirectory)
New-Item -ItemType Directory -Force -Path $scratch | Out-Null
$scratch = (Resolve-Path -LiteralPath $scratch).Path
$fixtureRoot = Join-Path $scratch 'fixtures'
$targetRoot = Join-Path $scratch 'target'
New-Item -ItemType Directory -Force -Path $fixtureRoot, $targetRoot | Out-Null
$log = Join-Path $scratch "$Label.log"
$cargoArgs = @('test', '--locked', '--offline', '--release', '-j', '3', '--bin', 'global-undo', 'ui_tests::history_perf::history_10000_offscreen_performance', '--', '--exact', '--ignored', '--nocapture', '--test-threads=1')
$saved = @{}
foreach ($key in 'GLOBALUNDO_PERF_ROOT','GLOBALUNDO_PERF_ROUNDS','CARGO_TARGET_DIR','CARGO_HOME','RUSTUP_HOME','PATH') {
    $saved[$key] = [Environment]::GetEnvironmentVariable($key)
}
try {
    $env:GLOBALUNDO_PERF_ROOT = $fixtureRoot
    $env:GLOBALUNDO_PERF_ROUNDS = [string]$Rounds
    $env:CARGO_TARGET_DIR = $targetRoot
    $ErrorActionPreference = 'Continue'
    & (Join-Path $PSScriptRoot 'cargo.ps1') -CargoArguments $cargoArgs 2>&1 | Tee-Object -FilePath $log
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
} finally {
    foreach ($key in $saved.Keys) {
        if ($null -eq $saved[$key]) {
            Remove-Item -LiteralPath "Env:$key" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($key, $saved[$key])
        }
    }
}
if ($code -ne 0) { throw "History performance test failed (exit=$code, log=$log)." }
$result = Get-Content -LiteralPath $log | Where-Object { $_ -match 'PERF_SUMMARY,\d+,' } | ForEach-Object { $_.Substring($_.IndexOf('PERF_SUMMARY,')) }
if ($result.Count -ne ($Rounds * 11 * 3)) { throw "Incomplete performance samples: $($result.Count) summaries." }
@('kind,round,operation,part,n,p50_ms,p95_ms,p99_ms,max_ms') + $result | Set-Content -LiteralPath (Join-Path $scratch "$Label-summary.csv") -Encoding utf8
