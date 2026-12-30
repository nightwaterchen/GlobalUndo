# 合成性能基准

从仓库根目录运行：

```powershell
$env:CARGO_TARGET_DIR = Join-Path ([IO.Path]::GetTempPath()) 'GlobalUndo-bench\target'
$env:TEMP = Join-Path ([IO.Path]::GetTempPath()) 'GlobalUndo-bench\temp'
$env:TMP = $env:TEMP
New-Item -ItemType Directory -Force -Path $env:TEMP | Out-Null
.\tools\cargo.ps1 -CargoArguments @('bench', '--bench', 'performance', '--locked', '-j', '2', '--', '--noplot')
```

Criterion 结果在 `$env:CARGO_TARGET_DIR\criterion`。所有输入均为合成数据；日志使用临时目录与当前账户的 DPAPI，不读取产品数据目录，也不安装输入钩子或操作剪贴板。

| 基准 | 输入与计时范围 |
| --- | --- |
| `text/diff_middle_edit` | 1 KiB / 100 KiB / 1 MiB ASCII 正文，中间替换为中文和 emoji 字形；含差分结果分配与析构 |
| `text/session_observe` | 相同编辑，每次从新会话开始；不计 `Session::new`，避免后续迭代变成无变化读取 |
| `ranking/recommendations` | 1k / 10k 条互不相同的近期合成记录，含排序与分组 |
| `store/open_1000_chains` | 打开、DPAPI 解密、解码 1k 条链，以及结果析构 |
| `store/update_and_flush_one_of_1000` | 每次更新一条链，含加密、写盘、fsync 与摊销的压缩；不计构造变更记录 |

每项预热 1 秒、目标测量 2 秒、20 个样本。可以用 Criterion 命令行选项增加样本和时长。不要把输出置信区间当作应用 p95/p99；这些基准也不代表 UI 帧耗时、后台空闲 CPU 或产品整体内存。磁盘基准受文件缓存、杀毒和硬件影响，比较时应保持条件一致。

Windows CI 运行 `tools/verify.ps1` 和这些基准，并上传结果。CI 不设未验证的硬性耗时阈值，不运行会抢占前台的跨进程采集测试。
