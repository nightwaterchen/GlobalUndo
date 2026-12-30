param([switch]$PauseLegacy,[string]$Test)
$ErrorActionPreference='Stop'
$projectRoot=Split-Path -Parent $PSScriptRoot
$knownRecorders=@(
    (Join-Path $projectRoot 'release\GlobalUndo-0.9.1\GlobalUndo.exe'),
    (Join-Path $projectRoot 'release\GlobalUndo-0.10.0-preview.3\GlobalUndo.exe'),
    (Join-Path $projectRoot 'release\GlobalUndo-0.10.0\GlobalUndo.exe')
)
$buildOutput=& (Join-Path $PSScriptRoot 'cargo.ps1') -CargoArguments @('test','--test','capture_flow','--no-run','--message-format','json','--locked','-j','2')
if ($LASTEXITCODE -ne 0) {throw '采集测试构建失败，现有录制器仍在运行。'}
$testBinary=$buildOutput | ForEach-Object {try {$_ | ConvertFrom-Json} catch {}} | Where-Object {$_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'capture_flow' -and $_.executable} | Select-Object -Last 1 -ExpandProperty executable
if (-not $testBinary) {throw '未找到采集测试程序。'}
$releasePrefix = (Join-Path $projectRoot 'release\')
$recorders=@(Get-Process GlobalUndo,global-undo -ErrorAction SilentlyContinue)
$unknown=@($recorders | Where-Object { $_.Path -notin $knownRecorders -and (-not $_.Path -or -not $_.Path.StartsWith($releasePrefix, [StringComparison]::OrdinalIgnoreCase)) })
if ($unknown.Count) {throw '检测到未识别的 GlobalUndo 实例，请先从其托盘退出，以免影响快捷键和用户记录。'}
if ($recorders.Count -and -not $PauseLegacy) {throw '现有录制器仍在运行；使用 -PauseLegacy 可临时正常退出并在测试后恢复。'}
if ($recorders.Count -and -not ('CaptureRecorderLifecycle' -as [type])) {
    Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class CaptureRecorderLifecycle {
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] static extern IntPtr OpenEvent(uint access, bool inherit, string name);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern IntPtr FindWindow(string cls, string name);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);
    public static bool IsRunning(string name) {
        var handle = OpenEvent(2, false, name);
        return handle != IntPtr.Zero && CloseHandle(handle);
    }
    public static bool IsReady(string name, uint expectedPid) {
        if (!IsRunning(name)) return false;
        if (name.EndsWith("Rust-exit", StringComparison.Ordinal)) {
            uint pid;
            GetWindowThreadProcessId(FindWindow("GlobalUndoRustTray", null), out pid);
            return pid == expectedPid;
        }
        return true;
    }
}
'@
}
$restore=@(foreach ($recorder in $recorders) {
    $info=Get-CimInstance Win32_Process -Filter ('ProcessId='+$recorder.Id)
    $prefix='^(?:"'+[regex]::Escape($recorder.Path)+'"|'+[regex]::Escape($recorder.Path)+')\s*'
    $arguments=$info.CommandLine -replace $prefix,''
    if ($arguments -notin @('','--autostart')) {throw '运行中的录制器使用自定义参数，请先从其托盘退出。'}
    $event=if ($recorder.Path -eq $knownRecorders[0]) {'Local\GlobalUndo-0.7-exit'} else {'Local\GlobalUndo-Rust-exit'}
    if (![CaptureRecorderLifecycle]::IsReady($event,$recorder.Id)) {throw '已有录制器没有就绪，请先处理其启动错误。'}
    $task=Get-ScheduledTask -ErrorAction SilentlyContinue | Where-Object {
        $_.TaskName -like 'GlobalUndo Startup Task-*' -and
        $_.Actions.Execute -eq $recorder.Path -and $_.Actions.Arguments -eq $arguments
    } | Select-Object -First 1
    [pscustomobject]@{ Process=$recorder; Path=$recorder.Path; Arguments=$arguments; Event=$event; Task=$task }
})
$previousArtifacts=$env:GLOBALUNDO_CAPTURE_ARTIFACTS
if (-not $previousArtifacts) {
    $env:GLOBALUNDO_CAPTURE_ARTIFACTS=Join-Path $projectRoot ('artifacts\capture-'+(Get-Date -Format 'yyyyMMdd-HHmmss'))
}
try {
    foreach ($recorder in $restore) {
        $quit=Start-Process -FilePath $recorder.Path -ArgumentList '--exit' -WindowStyle Hidden -PassThru
        if (-not $quit.WaitForExit(8000) -or -not $recorder.Process.WaitForExit(8000)) {
            throw '录制器未正常退出，未执行采集测试。'
        }
    }
    $tests=if ($Test) {@($Test)} else {
        & $testBinary --ignored --list --format terse |
            Where-Object { $_ -match ': test$' } |
            ForEach-Object { $_ -replace ': test$','' }
    }
    if (!$tests) {throw '未找到桌面验收用例。'}
    $captureExit=0
    foreach ($case in $tests) {
        # Each test owns process-wide capture hooks and must run in a fresh process.
        & $testBinary --ignored --nocapture --test-threads=1 --exact $case
        if ($LASTEXITCODE -ne 0) { $captureExit=$LASTEXITCODE }
    }
    Write-Output "Capture artifacts: $env:GLOBALUNDO_CAPTURE_ARTIFACTS"
    if ($captureExit -ne 0) {throw "采集测试失败，退出码 $captureExit"}
} finally {
    $env:GLOBALUNDO_CAPTURE_ARTIFACTS=$previousArtifacts
    foreach ($recorder in $restore) {
        if ($recorder.Process.HasExited -and -not (Get-Process GlobalUndo -ErrorAction SilentlyContinue | Where-Object {$_.Path -eq $recorder.Path})) {
            try {
                # Use the actual Explorer desktop, outside the runner's job.
                $shell=New-Object -ComObject Shell.Application
                $desktopHandle=0
                $desktop=$shell.Windows().FindWindowSW(0,$null,8,[ref]$desktopHandle,1)
                if (!$desktop -or !$desktopHandle) {throw 'Explorer 桌面不可用。'}
                $style=if ($recorder.Arguments) {4} else {1}
                $desktop.Document.Application.ShellExecute($recorder.Path,$recorder.Arguments,(Split-Path -Parent $recorder.Path),'open',$style)
            } catch {
                if (!$recorder.Task) {throw}
                $settle=(Get-Date).AddSeconds(4)
                while ((Get-ScheduledTask -TaskName $recorder.Task.TaskName -TaskPath $recorder.Task.TaskPath).State -eq 'Running' -and (Get-Date) -lt $settle) {
                    Start-Sleep -Milliseconds 100
                }
                Start-ScheduledTask -TaskName $recorder.Task.TaskName -TaskPath $recorder.Task.TaskPath
            }
            $deadline=(Get-Date).AddSeconds(5)
            do {
                $started=Get-Process GlobalUndo -ErrorAction SilentlyContinue | Where-Object {$_.Path -eq $recorder.Path}
                $ready=$started -and [CaptureRecorderLifecycle]::IsReady($recorder.Event,$started.Id)
                if (!$ready) {Start-Sleep -Milliseconds 100}
            } while (!$ready -and (Get-Date) -lt $deadline)
            if (!$ready) {throw "录制器恢复失败：$($recorder.Path)"}
            Write-Output "Recorder restored: $($started.Id)"
        }
    }
}
