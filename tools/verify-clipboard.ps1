# Run real-clipboard tests inside a newly created, non-interactive Window Station.
# Verifies child process runs on a different Window Station than the user desktop
# and confirms the user's desktop clipboard sequence number is unchanged before/after.
param(
    [string[]]$Filter = @('isolated_clipboard_')
)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$cargoScript = Join-Path $PSScriptRoot 'cargo.ps1'

Add-Type -TypeDefinition @"
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class GuWinSta {
    public const uint GENERIC_ALL = 0x10000000;
    public const uint MAXIMUM_ALLOWED = 0x02000000;
    public const int UOI_NAME = 2;
    public const uint STARTF_USESTDHANDLES = 0x00000100;
    public const uint CREATE_NO_WINDOW = 0x08000000;
    public const uint HANDLE_FLAG_INHERIT = 0x00000001;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct STARTUPINFO {
        public uint cb;
        public string lpReserved;
        public string lpDesktop;
        public string lpTitle;
        public uint dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
        public ushort wShowWindow, cbReserved2;
        public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct PROCESS_INFORMATION {
        public IntPtr hProcess, hThread;
        public uint dwProcessId, dwThreadId;
    }

    [DllImport("user32.dll", SetLastError = true)]
    public static extern IntPtr GetProcessWindowStation();
    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool SetProcessWindowStation(IntPtr hWinSta);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr CreateWindowStationW(string lpwinsta, uint dwFlags, uint dwDesiredAccess, IntPtr lpsa);
    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool CloseWindowStation(IntPtr hWinSta);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr CreateDesktopW(string lpszDesktop, IntPtr lpszDevice, IntPtr pDevmode, uint dwFlags, uint dwDesiredAccess, IntPtr lpsa);
    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool CloseDesktop(IntPtr hDesktop);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool GetUserObjectInformationW(IntPtr hObj, int nIndex, StringBuilder pvInfo, uint nLength, out uint lpnLengthNeeded);
    [DllImport("user32.dll")]
    public static extern uint GetClipboardSequenceNumber();

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool CreateProcessW(string lpApplicationName, StringBuilder lpCommandLine, IntPtr lpProcessAttributes, IntPtr lpThreadAttributes, bool bInheritHandles, uint dwCreationFlags, IntPtr lpEnvironment, string lpCurrentDirectory, ref STARTUPINFO lpStartupInfo, out PROCESS_INFORMATION lpProcessInformation);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GetExitCodeProcess(IntPtr hProcess, out uint lpExitCode);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool TerminateProcess(IntPtr hProcess, uint uExitCode);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool CloseHandle(IntPtr hObject);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool SetHandleInformation(IntPtr hObject, uint dwMask, uint dwFlags);

    public static string GetStationName(IntPtr h) {
        var sb = new StringBuilder(256);
        uint needed;
        if (!GetUserObjectInformationW(h, UOI_NAME, sb, (uint)(sb.Capacity * 2), out needed))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        return sb.ToString();
    }

    public static uint RunInDesktop(string desktopName, string commandLine, string workDir, string logPath, uint timeoutMs) {
        using (var outFs = new System.IO.FileStream(logPath, System.IO.FileMode.Create, System.IO.FileAccess.Write, System.IO.FileShare.ReadWrite)) {
            IntPtr hOut = outFs.SafeFileHandle.DangerousGetHandle();
            SetHandleInformation(hOut, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            var si = new STARTUPINFO();
            si.cb = (uint)Marshal.SizeOf(typeof(STARTUPINFO));
            si.lpDesktop = desktopName;
            si.dwFlags = STARTF_USESTDHANDLES;
            si.hStdInput = IntPtr.Zero;
            si.hStdOutput = hOut;
            si.hStdError = hOut;
            PROCESS_INFORMATION pi;
            var cmd = new StringBuilder(commandLine);
            if (!CreateProcessW(null, cmd, IntPtr.Zero, IntPtr.Zero, true, CREATE_NO_WINDOW, IntPtr.Zero, workDir, ref si, out pi))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            try {
                uint wait = WaitForSingleObject(pi.hProcess, timeoutMs);
                if (wait != 0) {
                    TerminateProcess(pi.hProcess, 2);
                    throw new TimeoutException("Isolated window station child timed out.");
                }
                uint code;
                if (!GetExitCodeProcess(pi.hProcess, out code))
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                return code;
            } finally {
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
            }
        }
    }
}
"@

# Build test binaries first outside the isolated station so compilation doesn't happen inside the timeout window.
$metaJson = & $cargoScript -CargoArguments @('test', '--locked', '--no-run', '--message-format=json')
if ($LASTEXITCODE -ne 0) { throw 'Failed to compile test binaries.' }
$testBins = @()
foreach ($line in $metaJson) {
    if ($line -match '^\{') {
        $obj = $line | ConvertFrom-Json
        if ($obj.reason -eq 'compiler-artifact' -and $obj.executable -and $obj.profile.test) {
            if ($obj.target.kind -contains 'lib' -or $obj.target.kind -contains 'bin') {
                $testBins += [string]$obj.executable
            }
        }
    }
}
if ($testBins.Count -eq 0) { throw '未找到已编译的测试可执行文件。' }

$seqBefore = [GuWinSta]::GetClipboardSequenceNumber()
$oldSta = [GuWinSta]::GetProcessWindowStation()
$parentName = [GuWinSta]::GetStationName($oldSta)
$newSta = [IntPtr]::Zero
$newDesk = [IntPtr]::Zero
$isolatedName = ''

try {
    $newSta = [GuWinSta]::CreateWindowStationW($null, 0, [GuWinSta]::MAXIMUM_ALLOWED, [IntPtr]::Zero)
    if ($newSta -eq [IntPtr]::Zero) {
        Write-Warning "隔离失败：无法创建独立窗口站，真实剪贴板测试记为【未执行】。"
        exit 2
    }
    if (-not [GuWinSta]::SetProcessWindowStation($newSta)) {
        Write-Warning "隔离失败：无法切换到独立窗口站，真实剪贴板测试记为【未执行】。"
        exit 2
    }
    $isolatedName = [GuWinSta]::GetStationName($newSta)
    if ($isolatedName -ieq $parentName -or $isolatedName -ieq 'WinSta0') {
        [void][GuWinSta]::SetProcessWindowStation($oldSta)
        Write-Warning "隔离失败：新窗口站名称异常 ($isolatedName)，真实剪贴板测试记为【未执行】。"
        exit 2
    }
    $newDesk = [GuWinSta]::CreateDesktopW('Default', [IntPtr]::Zero, [IntPtr]::Zero, 0, [GuWinSta]::MAXIMUM_ALLOWED, [IntPtr]::Zero)
    [void][GuWinSta]::SetProcessWindowStation($oldSta)
    if ($newDesk -eq [IntPtr]::Zero) {
        Write-Warning "隔离失败：无法在独立窗口站创建桌面，真实剪贴板测试记为【未执行】。"
        exit 2
    }

    $desktopPath = "$isolatedName\Default"
    $logFile = Join-Path $env:TEMP ("gu-winsta-probe-" + [guid]::NewGuid().ToString('N') + '.log')

    # Step 1: Verify child process truly observes the isolated Window Station (not parent's WinSta0).
    $probeCmd = 'powershell.exe -NoProfile -NonInteractive -Command "Add-Type -TypeDefinition ''using System; using System.Runtime.InteropServices; using System.Text; public static class P { [DllImport(\"user32.dll\")] public static extern IntPtr GetProcessWindowStation(); [DllImport(\"user32.dll\", CharSet=CharSet.Unicode)] public static extern bool GetUserObjectInformationW(IntPtr h, int i, StringBuilder s, uint l, out uint n); }''; $sb=New-Object System.Text.StringBuilder 256; $n=0; [void][P]::GetUserObjectInformationW([P]::GetProcessWindowStation(),2,$sb,512,[ref]$n); Write-Output $sb.ToString()"'
    $probeCode = [GuWinSta]::RunInDesktop($desktopPath, $probeCmd, $projectRoot, $logFile, 15000)
    $childSta = (Get-Content -LiteralPath $logFile -Raw).Trim()
    Remove-Item -LiteralPath $logFile -ErrorAction SilentlyContinue
    if ($probeCode -ne 0 -or $childSta -ne $isolatedName -or $childSta -ieq $parentName) {
        Write-Warning "隔离核验失败 (parent=$parentName, expected=$isolatedName, child=$childSta, exit=$probeCode)，真实剪贴板测试记为【未执行】。"
        exit 2
    }
    Write-Host "已确认隔离窗口站：parent=$parentName, child=$childSta"

    $prevIso = $env:GU_ISOLATED_WINSTA
    $env:GU_ISOLATED_WINSTA = 'yes'
    $totalPassed = 0
    $failed = $false
    try {
        foreach ($bin in $testBins) {
            foreach ($f in $Filter) {
                $runLog = Join-Path $env:TEMP ("gu-winsta-test-" + [guid]::NewGuid().ToString('N') + '.log')
                $cmd = "`"$bin`" --ignored --nocapture --test-threads=1 $f"
                $rc = [GuWinSta]::RunInDesktop($desktopPath, $cmd, $projectRoot, $runLog, 60000)
                $out = Get-Content -LiteralPath $runLog -Raw -ErrorAction SilentlyContinue
                Remove-Item -LiteralPath $runLog -ErrorAction SilentlyContinue
                if ($out -match 'running (\d+) test' -and [int]$Matches[1] -gt 0) {
                    Write-Host "--- $(Split-Path -Leaf $bin) [$f] (exit=$rc) ---"
                    Write-Host $out
                }
                if ($out -match 'test result: ok\. (\d+) passed') {
                    $totalPassed += [int]$Matches[1]
                }
                if ($rc -ne 0) { $failed = $true }
            }
        }
    } finally {
        $env:GU_ISOLATED_WINSTA = $prevIso
    }

    $seqAfter = [GuWinSta]::GetClipboardSequenceNumber()
    if ($seqBefore -ne $seqAfter) {
        throw "隔离运行期间桌面剪贴板序号发生变化 (before=$seqBefore, after=$seqAfter)！"
    }
    if ($failed) {
        throw "隔离窗口站中的真实剪贴板测试失败（桌面剪贴板序号未变：$seqBefore）。"
    }
    if ($totalPassed -eq 0) {
        throw "过滤器 $($Filter -join ',') 未匹配到任何已忽略的真实剪贴板测试。"
    }
    Write-Host "隔离真实剪贴板测试全部通过（共 $totalPassed 项），桌面剪贴板序号保持不变 ($seqBefore)。"
} finally {
    if ($newDesk -ne [IntPtr]::Zero) { [void][GuWinSta]::CloseDesktop($newDesk) }
    if ($newSta -ne [IntPtr]::Zero) { [void][GuWinSta]::CloseWindowStation($newSta) }
}
