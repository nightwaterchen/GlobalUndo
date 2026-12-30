param([string]$OutputRoot = '')
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
# 发布源码取自同一次构建对应的 Git 提交。解压源码后可直接用 cargo.ps1 构建。
$commit = git -C $projectRoot rev-parse --verify HEAD
if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath (Join-Path $projectRoot '.git'))) {
    throw '制作发行包请在 GlobalUndo 的 Git 工作树中运行。'
}
$changes = git -C $projectRoot status --porcelain --untracked-files=normal
if ($LASTEXITCODE -ne 0 -or $changes) { throw '请先核对并提交待发布的修改。' }
$localConfig = Join-Path $PSScriptRoot 'local-env.json'
$buildConfig = if (Test-Path -LiteralPath $localConfig) { Get-Content -LiteralPath $localConfig -Encoding UTF8 -Raw | ConvertFrom-Json } else { $null }
$remapFlags = [System.Collections.Generic.List[string]]::new()
$remapFlags.Add("--remap-path-prefix=$projectRoot=/workspace")
if ($buildConfig -and $buildConfig.ToolchainHome) {
    $remapFlags.Add("--remap-path-prefix=$(Join-Path $buildConfig.ToolchainHome 'cargo')=/cargo")
    $remapFlags.Add("--remap-path-prefix=$(Join-Path $buildConfig.ToolchainHome 'rustup')=/rustup")
}
if ($env:CARGO_HOME) { $remapFlags.Add("--remap-path-prefix=$($env:CARGO_HOME)=/cargo") }
if ($env:RUSTUP_HOME) { $remapFlags.Add("--remap-path-prefix=$($env:RUSTUP_HOME)=/rustup") }
if ($env:USERPROFILE) {
    $remapFlags.Add("--remap-path-prefix=$(Join-Path $env:USERPROFILE '.cargo')=/cargo")
    $remapFlags.Add("--remap-path-prefix=$(Join-Path $env:USERPROFILE '.rustup')=/rustup")
}
if ($buildConfig -and $buildConfig.TargetDirectory) {
    $remapFlags.Add("--remap-path-prefix=$($buildConfig.TargetDirectory)=/target")
}
if ($env:CARGO_TARGET_DIR -and $env:CARGO_TARGET_DIR -ne $buildConfig.TargetDirectory) {
    $remapFlags.Add("--remap-path-prefix=$env:CARGO_TARGET_DIR=/target")
}
$remapFlags.Add('-Clink-arg=/PDBALTPATH:%_PDB%')
$remapFlags.Add('-Ctarget-feature=+crt-static')
$prevEncodedFlags = $env:CARGO_ENCODED_RUSTFLAGS
try {
    $env:CARGO_ENCODED_RUSTFLAGS = ($remapFlags -join [char]0x1f)
    # 仅在发布目标上静态链接 CRT，避免影响宿主的构建脚本和过程宏。
    & (Join-Path $PSScriptRoot 'cargo.ps1') -CargoArguments @('build', '--release', '--locked', '--target', 'x86_64-pc-windows-msvc')
    if ($LASTEXITCODE -ne 0) { throw 'Release build failed.' }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $prevEncodedFlags
}
$rawMeta = & (Join-Path $PSScriptRoot 'cargo.ps1') -CargoArguments @('metadata', '--locked', '--format-version', '1', '--filter-platform', 'x86_64-pc-windows-msvc')
if ($LASTEXITCODE -ne 0) { throw 'Failed to read Cargo metadata.' }
$metadata = $rawMeta | ConvertFrom-Json
$executable = Join-Path $metadata.target_directory 'x86_64-pc-windows-msvc\release\global-undo.exe'
if (-not (Test-Path -LiteralPath $executable)) { throw 'Run cargo build --release --locked first.' }
& (Join-Path $PSScriptRoot 'check-distribution-imports.ps1') -Executable $executable

$releaseRoot = if ($OutputRoot) { [IO.Path]::GetFullPath($OutputRoot) } else { Join-Path $projectRoot 'release' }
New-Item -ItemType Directory -Path $releaseRoot -Force | Out-Null
$version = ($metadata.packages | Where-Object { $_.id -eq $metadata.resolve.root }).version
if ($version -notmatch '^\d+\.\d+\.\d+$' -or (Get-Item -LiteralPath $executable).VersionInfo.FileVersion -ne $version) {
    throw '发布程序版本与 Cargo 版本不一致，已停止打包。'
}
$destination = Join-Path $releaseRoot "GlobalUndo-$version"
$zipPath = Join-Path $releaseRoot "GlobalUndo-$version-win-x64.zip"
$sourceZipPath = Join-Path $releaseRoot "GlobalUndo-$version-source.zip"
$checksumsPath = Join-Path $releaseRoot "GlobalUndo-$version-SHA256SUMS.txt"
function Assert-GlobalUndoPackageDirectory([string]$Path) {
    $localFiles = Get-ChildItem -LiteralPath $Path -Force | Where-Object {
        $_.Name -match '^(?:Data|Data\.location\.json|DemoData|VerificationData|\.data-import-.*|.*\.gubak|records\.dat.*|settings\.json|vault\..*)$'
    }
    if ($localFiles) {
        throw "输出目录存在数据库、迁移配置或本地资料，已停止打包。请用 -OutputRoot 指定独立的空输出目录。$Path"
    }
}
if ((Get-Process -Name GlobalUndo -ErrorAction SilentlyContinue).Path -contains (Join-Path $destination 'GlobalUndo.exe')) {
    throw '此版本正在运行，请从托盘正常退出后再打包。'
}
if (Test-Path -LiteralPath $destination) {
    $existing = Get-Item -LiteralPath $destination
    Assert-GlobalUndoPackageDirectory $existing.FullName
    if ($existing.LinkType -or $existing.Parent.FullName -ne $releaseRoot -or $existing.Name -ne "GlobalUndo-$version") {
        throw '发布目录不符合预期，已停止打包。'
    }
    Remove-Item -LiteralPath $existing.FullName -Recurse -Force
}
if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
if (Test-Path -LiteralPath $checksumsPath) { Remove-Item -LiteralPath $checksumsPath -Force }
New-Item -ItemType Directory -Path $destination -Force | Out-Null

Copy-Item -LiteralPath $executable -Destination (Join-Path $destination 'GlobalUndo.exe')
$docFolder = New-Item -ItemType Directory -Path (Join-Path $destination 'docs')
foreach ($doc in @('v1.0-validation.md')) {
    $body = [IO.File]::ReadAllText((Join-Path $projectRoot "docs\$doc"))
    [IO.File]::WriteAllText((Join-Path $docFolder.FullName $doc), $body, [Text.UTF8Encoding]::new($false))
}
Copy-Item -LiteralPath (Join-Path $projectRoot 'design\当前交互.md') -Destination (Join-Path $destination 'DESIGN.md')
Copy-Item -LiteralPath (Join-Path $projectRoot 'LICENSE') -Destination (Join-Path $destination 'LICENSE')
Copy-Item -LiteralPath (Join-Path $projectRoot 'NOTICE') -Destination (Join-Path $destination 'NOTICE')
$sourceInfo = [IO.File]::ReadAllText((Join-Path $projectRoot 'SOURCE-CODE.md')).Replace('GlobalUndo-<version>-source.zip', "GlobalUndo-$version-source.zip")
[IO.File]::WriteAllText((Join-Path $destination 'SOURCE-CODE.md'), $sourceInfo, [Text.UTF8Encoding]::new($false))

$credits = Join-Path $destination 'licenses'
New-Item -ItemType Directory -Path $credits -Force | Out-Null
$notices = New-Object System.Collections.Generic.List[string]
$notices.Add('# Third-party dependencies')
$notices.Add('Third-party open-source license texts below cover all non-dev Rust dependencies (normal and build dependencies) resolved from the locked Cargo graph.')
$nodes = @{}
foreach ($node in $metadata.resolve.nodes) { $nodes[$node.id] = $node }
$active = [Collections.Generic.HashSet[string]]::new()
$pending = [Collections.Generic.Stack[string]]::new()
$pending.Push($metadata.resolve.root)
while ($pending.Count) {
    $id = $pending.Pop()
    if ($active.Add($id)) {
        foreach ($dependency in $nodes[$id].deps) {
            $nonDev = @($dependency.dep_kinds | Where-Object { $_.kind -ne 'dev' })
            if ($nonDev.Count -gt 0) {
                $pending.Push($dependency.pkg)
            }
        }
    }
}
$missingLicenses = New-Object System.Collections.Generic.List[string]
$supplementRoot = Join-Path $projectRoot 'resources\licenses'
foreach ($package in ($metadata.packages | Where-Object { $_.source -and $active.Contains($_.id) } | Sort-Object name, version)) {
    $notices.Add("`n## $($package.name) $($package.version)`nLicense: $($package.license)`nRepository: $($package.repository)")
    $source = Split-Path -Parent $package.manifest_path
    $texts = @(Get-ChildItem -LiteralPath $source -File | Where-Object { $_.Name -match '^(LICENSE|COPYING|NOTICE|COPYRIGHT)([-._].*)?$' })
    $licenseFolder = Join-Path $source 'LICENSES'
    if (Test-Path -LiteralPath $licenseFolder) { $texts += Get-ChildItem -LiteralPath $licenseFolder -File }
    $supplementFolder = Join-Path $supplementRoot ($package.name + '-' + $package.version)
    if ($texts.Count -eq 0 -and (Test-Path -LiteralPath $supplementFolder)) {
        $texts += Get-ChildItem -LiteralPath $supplementFolder -File
    }
    if ($texts.Count -eq 0) {
        $missingLicenses.Add("$($package.name) $($package.version) ($($package.license))")
        continue
    }
    $folder = Join-Path $credits ($package.name + '-' + $package.version)
    New-Item -ItemType Directory -Path $folder -Force | Out-Null
    foreach ($license in $texts) { Copy-Item -LiteralPath $license.FullName -Destination (Join-Path $folder $license.Name) }
}
if ($missingLicenses.Count -gt 0) {
    throw ("以下实际分发依赖缺少许可文本，已中止打包：" + ($missingLicenses -join '; '))
}
[IO.File]::WriteAllLines((Join-Path $destination 'THIRD-PARTY-NOTICES.md'), $notices, [Text.UTF8Encoding]::new($false))

$usage = @"
# 全局撤销 $version · 纯 Rust 原生版

本开源候选包未签名。程序包和对应源码的 SHA-256 校验值见 GlobalUndo-$version-SHA256SUMS.txt。已测范围和待验收项目见 [发布检查](docs/v1.0-validation.md)。

应用写入文字后立即清空输入框，程序可能来不及读到末尾。重要长文请另存草稿。

将程序放在当前账户可写的文件夹内，运行 GlobalUndo.exe。Windows x64 发行程序静态链接 MSVC C 运行库，无需另装 Visual C++ Redistributable。安装和解压运行都默认使用程序旁的 Data 文件夹。右键托盘 → 数据管理 → 检查完整性与占用，可以查看实际位置。程序不调用云端模型，未启用局域网传输。

首次升级时，如果 Data 为空且没有本地选址配置，程序会检查旧版资料库，沿用已手动选择的位置，或复制并核验旧默认库后再启用。旧原件保留。以后请先正常退出，再在原目录更新程序，保留 Data 和 Data.location.json。同一账户搬动程序时也要带上这些文件。换机或重装前请另做带独立备份密码的完整备份，免密库依赖原 Windows 账户。

GlobalUndo 项目本身按 GNU GPL v3 或更高版本（GPL-3.0-or-later）发布。完整许可证见 LICENSE，版权声明见 NOTICE，对应源代码说明见 SOURCE-CODE.md；同一输出目录会生成 GlobalUndo-$version-source.zip。第三方依赖的许可证见 THIRD-PARTY-NOTICES.md 与 licenses/。

## 核心能力
- 所有可配置操作都能绑定多组全局键和软件专属键。选好操作和适用软件后，在同一页点击已有按键重录，或点「＋ 添加快捷键」再按组合键。按 Esc 取消本次录入，点「移除」只删这一组。可连续修改多项，最后点「保存」。「适用软件」在进程名前显示应用图标，例如 Edge 对应 msedge.exe。也可手填进程名。在记事本中添加 Ctrl+Q 唤出票夹后，全局 Alt+· 仍然可用。切到其他软件后，Ctrl+Q 恢复原用途。进程名相同的窗口共用设置。单条记录和收藏分类可从右键菜单设置。
- 按 Alt+·（数字 1 左侧的键）唤出票夹，按 Ctrl + Alt + Z 撤回输入。右键托盘或票夹空白处，点击「打开位置」正上方的「设置快捷键…」即可修改。全局唤出或撤回键全部留空时恢复该项默认键。唤出时默认选中首条。在新版 Outlook 的「添加电子邮件帐户」窗口中，松开 Alt 后焦点会留在原输入框。单击、双击或按 Enter 尝试回贴到原窗口。请先确认输入框，目标变化时可改用手动粘贴。Ctrl+1..9,0 秒贴前 10 条，Shift+Enter 纯文本粘贴，Ctrl+C 只复制，Delete 删除，F3 展开大图或长文预览，直接敲字自动盲打搜索。
- 「全部」「剪贴板」取用条目后立即置顶。「收藏」专页保持原有收藏顺序，仅累加使用次数（可右键手动移到顶部）。第二行按应用或收藏分类筛选，左右箭头或滚轮翻看更多选项。有空间时票夹会避开名单中的其他窗口。
- 全部页右上角可切换「分组」与「全部显示」。「全部显示」逐条列出已保存的版本和片段。「分组」按应用和日期归类。同组重复的普通正文折叠成一张，连续小幅修改的长稿优先展示最新稿，能核对原文的改词和续写合成整稿。展开可看原件，搜索旧词可直接取用旧稿。清空后另写的下一句单独保留。
- 支持剪贴板文字与图片（PNG 透明图、DIB 位图与资源管理器复制的本地图片文件，单图上限 20 MB，自动跳过表格软件复制文字附带的单元格位图）：按 SHA-256 去重并以加密侧车文件保存，图片写入失败自动排队补写且写盘提交成功后再回收孤儿图片；列表内以纯黑底展示高清缩略图与分辨率角标（完整保留原图透明通道），支持单击/双击直接贴图、OLE 拖放及一键存入收藏。剪贴板/拖放文件格式严格提供历史快照，原文件被替换也不会发送错图；仅在接收方需要文件时按需生成受程序管理的临时图，并在拖放取消、剪贴板易主、锁定、清空或退出时自动清理。
- 收藏默认有「提示词」，点击加号可自建分类。选中分类后用「＋粘贴」或 Ctrl+V 存入文字或图片，也可右键已有票据归类。收藏不会因条数或天数被清理。错字统计已停用。
- 仅在明确受保护时暂停采集：排除名单进程整窗暂停，明确标记为密码的输入框仅暂停该控件本身（含迟到密码标记的同控件精确撤回，不误删同窗普通框）；开启截图隐藏的聊天窗口、未声明密码属性或跨进程渲染的输入框均继续尝试采集，实际可读性取决于应用提供的接口，自动排除滑块、进度条、列表项等非文本控件与只读网页文档；WPS / Word 文档通过系统运行对象表只读通道覆盖并按应用与窗口归属严格区分多实例；发键回贴前复核原目标窗口、焦点句柄、进程实例、已捕获的受保护状态和剪贴板序号，目标变化或受保护时降级为仅复制并在原生顶栏明确提示失败或拦截原因。普通文本框中的私密文字可能被记录，可从右键菜单暂停。
- 右键托盘图标、票夹空白处或票据，移到带箭头的菜单项就展开，上下换行立即切换。斜移进入子菜单时会短暂保留原菜单。
- 右键托盘或票夹空白处，进入「数据管理 → 立即备份」。完整备份包含记录、图片、分类及设置。留空密码仅限当前 Windows 账户恢复，换机前请设置独立备份密码。主密码库请妥善保管原主密码。
- 「数据管理 → 从备份恢复」先预览，可合并或完整替换。替换前会再次确认并留下恢复前副本。主密码库的本机原生备份只能完整恢复。自动备份默认关闭，支持每日或每周，可选择目录和保留份数。升级前副本、恢复前备份、手动备份均不参与轮换。
- 也可从「数据管理」预览并导入 TXT、CSV 或 JSON 明文记录，检查、整理或迁移数据库。迁移下次启动生效，原目录保留。明文导出默认只保存文件，勾选后才同时复制。加密备份不会写入剪贴板。
- 按住 Ctrl 单击逐条选择，Shift 连选，按 Enter 合并粘贴。支持 HTML、RTF 和多文件路径。右键可选择特殊粘贴、编辑描述、固定置顶、批量归类，或在「更多操作」里比较两条文字、生成本地二维码、导出所选、设置独立剪贴板。
- 在「票夹工具与设置」配置分隔符、倒序和外观。Ctrl+N 新建，F2 编辑，Ctrl+Shift+F 高级搜索。详细交互与数据边界见 DESIGN.md。
- 本地主密码与静默自动锁定：默认免密模式（AES-256-GCM + Windows DPAPI 当前账户保护）。也可在托盘右键「加密与自动锁定」或窗口右键菜单中开启本地主密码（Argon2id + AES-256-GCM + X25519 公钥只写信箱）：支持关闭窗口即锁（授权取用先完成后再锁）、静默 5 / 15 / 30 分钟自动锁定，以及系统锁屏与睡眠休眠自动锁定；主密码开关采用隔离核验与原子切换，半完成状态可恢复且不丢稿；单张损坏图片保留原件并标示不可读，不阻断文字解锁；锁定时立即从内存擦除私钥、历史明文、缩略图、预览缓存与临时图片，后台仍仅凭公钥单向加密记录新输入（已暂停时顶栏明确显示「已锁定 · 已暂停」），解锁后自动合并。

## 启动参数
- 双击：显示桌面票夹并开始记录
- --autostart：只进托盘并开始记录（开启开机自启后自动注册当前账户登录任务）
- --data-dir <目录>：为本次启动指定资料库目录，优先于默认位置
- --demo：仅加载合成演示数据
- --exit：正常退出正在运行的实例

本包对应的 Git 提交为 $commit。第三方开源依赖许可位于 licenses/ 与 THIRD-PARTY-NOTICES.md。
"@
[IO.File]::WriteAllText((Join-Path $destination 'README.md'), $usage, [Text.UTF8Encoding]::new($false))
$now = Get-Date
Get-ChildItem -LiteralPath $destination -Recurse | Where-Object { $_.LastWriteTime.Year -lt 1981 } | ForEach-Object { $_.LastWriteTime = $now }
Add-Type -AssemblyName System.IO.Compression.FileSystem
Assert-GlobalUndoPackageDirectory $destination
[IO.Compression.ZipFile]::CreateFromDirectory($destination, $zipPath)

$sourceItems = @(
    '.gitignore', 'Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'build.rs',
    'README.md', 'LICENSE', 'NOTICE', 'SOURCE-CODE.md',
    'src', 'tests', 'examples', 'benches', 'resources', 'tools', 'design', 'docs', '.github'
)
$files = git -C $projectRoot -c core.quotePath=false ls-tree -r --name-only $commit -- $sourceItems
if ($LASTEXITCODE -ne 0 -or !$files) { throw '无法核对已提交的源码清单。' }
foreach ($file in $files) {
    if ($file -match '(^|/)(Data\.location\.json|local-env\.json|settings\.json|records\.dat.*|globalundo\.log.*|vault\.(dat|key|dropbox).*|\.env.*|.*\.(dmp|log|pfx|p12|pem|bundle|gubak|dto|zdb|db|sqlite3?)|(?:Data|DemoData|VerificationData|target|artifacts|release|rollback|images)/.*)$') {
        throw "源码清单中含有本地数据或构建产物，已停止打包。$file"
    }
}
$changes = git -C $projectRoot status --porcelain --untracked-files=normal
if ($LASTEXITCODE -ne 0 -or $changes -or (git -C $projectRoot rev-parse HEAD) -ne $commit) {
    throw '构建期间源码发生变化，请重新核对。'
}
git -C $projectRoot -c core.autocrlf=false archive --format=zip --output=$sourceZipPath $commit -- $sourceItems
if ($LASTEXITCODE -ne 0) { throw '生成对应源码包失败。' }
$checksumLines = @(
    "$(Get-FileHash -LiteralPath (Join-Path $destination 'GlobalUndo.exe') -Algorithm SHA256 | Select-Object -ExpandProperty Hash)  GlobalUndo-$version/GlobalUndo.exe",
    "$(Get-FileHash -LiteralPath $zipPath -Algorithm SHA256 | Select-Object -ExpandProperty Hash)  GlobalUndo-$version-win-x64.zip",
    "$(Get-FileHash -LiteralPath $sourceZipPath -Algorithm SHA256 | Select-Object -ExpandProperty Hash)  GlobalUndo-$version-source.zip"
)
[IO.File]::WriteAllLines($checksumsPath, $checksumLines, [Text.UTF8Encoding]::new($false))
Write-Output $destination
