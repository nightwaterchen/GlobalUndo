# 对应源代码

GlobalUndo 的二进制发行包必须与对应源代码一起提供。打包脚本会在同一输出目录生成 `GlobalUndo-<version>-source.zip`，版本号取自 Cargo.toml，其中包含构建该版本程序所需的 Cargo 清单、源代码、测试、资源、构建脚本、设计文档和许可证文件。

项目仓库地址为 <https://github.com/nightwaterchen/GlobalUndo>。发布时应把二进制包、对应源代码 ZIP 和校验值一起发布，并确保源代码来自构建该二进制的同一提交或同一工作树。

项目本身按 GNU GPL v3 或更高版本（`GPL-3.0-or-later`）发布。第三方依赖的许可证继续见 `THIRD-PARTY-NOTICES.md` 和 `licenses/`。

## 在 Windows x64 上构建

安装 Rustup、MSVC C++ 生成工具和 Windows SDK。在源码包根目录打开 PowerShell，运行下列命令。

```powershell
$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS
try {
    $env:CARGO_ENCODED_RUSTFLAGS = '-Ctarget-feature=+crt-static'
    .\tools\cargo.ps1 build --release --locked --target x86_64-pc-windows-msvc
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
}
```

编译结果默认为 `target\x86_64-pc-windows-msvc\release\global-undo.exe`。上述参数在发行目标中静态链接 MSVC C 运行库。首次构建可能需要下载锁定的工具链和依赖。生成发行包时还需要同一提交的干净 Git 工作树，运行 `.\tools\package.ps1`。打包脚本会验证目标架构及导入表，并生成与实际版本匹配的对应源代码说明。发行包中的 README.md 记录对应提交号。
