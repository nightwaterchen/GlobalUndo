$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class GuClipboardSeq {
    [DllImport("user32.dll")]
    public static extern uint GetClipboardSequenceNumber();
}
"@

$seqBefore = [GuClipboardSeq]::GetClipboardSequenceNumber()
& (Join-Path $PSScriptRoot 'cargo.ps1') -CargoArguments @('test', '--locked')
$code = $LASTEXITCODE
$seqAfter = [GuClipboardSeq]::GetClipboardSequenceNumber()

if ($code -ne 0) { throw "Rust verification tests failed (exit=$code)." }
if ($seqBefore -ne $seqAfter) {
    throw "默认测试改变了桌面剪贴板序号 (before=$seqBefore, after=$seqAfter)，已违反隔离要求。"
}
Write-Host "默认测试全部通过，桌面剪贴板序号保持不变 ($seqBefore)。"
