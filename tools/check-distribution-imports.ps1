param([Parameter(Mandatory=$true)][string]$Executable)
$ErrorActionPreference = 'Stop'

# PE/COFF：检查 Win64 的普通导入与延迟导入，避免依赖开发机已安装的 VC 运行库。
$reader = [IO.BinaryReader]::new([IO.File]::OpenRead((Resolve-Path -LiteralPath $Executable).Path))
try {
    $stream = $reader.BaseStream
    if ($reader.ReadUInt16() -ne 0x5a4d) { throw '无效的 PE 文件。' }
    $stream.Position = 0x3c
    $stream.Position = $reader.ReadUInt32()
    if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) { throw '发行程序不是 Windows x64 PE。' }
    $sectionCount = $reader.ReadUInt16()
    $stream.Position += 12
    $optionalSize = $reader.ReadUInt16()
    $stream.Position += 2
    $optionalStart = $stream.Position
    if ($optionalSize -lt 112 -or $reader.ReadUInt16() -ne 0x20b) { throw '无效的 PE32+ 选项头。' }
    $stream.Position = $optionalStart + 108
    $directoryCount = $reader.ReadUInt32()
    if ($directoryCount -gt [Math]::Floor(($optionalSize - 112) / 8)) { throw '无效的 PE 导入目录。' }
    $directories = @()
    for ($i = 0; $i -lt $directoryCount; $i++) {
        $directories += @{ Rva = $reader.ReadUInt32(); Size = $reader.ReadUInt32() }
    }
    $sections = @()
    $stream.Position = $optionalStart + $optionalSize
    for ($i = 0; $i -lt $sectionCount; $i++) {
        $stream.Position += 12
        $sections += @{ Rva = $reader.ReadUInt32(); Size = $reader.ReadUInt32(); Offset = $reader.ReadUInt32() }
        $stream.Position += 16
    }
    function Get-PeFileOffset([uint32]$Rva) {
        foreach ($section in $sections) {
            if ($Rva -ge $section.Rva -and [long]$Rva -lt ([long]$section.Rva + $section.Size)) {
                return [long]$section.Offset + ($Rva - $section.Rva)
            }
        }
        throw "PE 地址无法映射到文件中的区段：$Rva"
    }
    $imports = @()
    foreach ($table in @(@{ Index = 1; EntrySize = 20; NameOffset = 12 }, @{ Index = 13; EntrySize = 32; NameOffset = 4 })) {
        if ($table.Index -ge $directories.Count -or !$directories[$table.Index].Rva) { continue }
        $directory = $directories[$table.Index]
        $terminated = $false
        for ($offset = 0; $offset + $table.EntrySize -le $directory.Size; $offset += $table.EntrySize) {
            $stream.Position = Get-PeFileOffset ($directory.Rva + $offset)
            $entry = [IO.BinaryReader]::new([IO.MemoryStream]::new($reader.ReadBytes($table.EntrySize)))
            try {
                $attributes = $entry.ReadUInt32()
                $entry.BaseStream.Position = $table.NameOffset
                $nameRva = $entry.ReadUInt32()
            } finally { $entry.Dispose() }
            if (!$nameRva) { $terminated = $true; break }
            if ($table.Index -eq 13 -and $attributes -ne 1) { throw '不支持的 PE 延迟导入描述符。' }
            $stream.Position = Get-PeFileOffset $nameRva
            $name = [Text.StringBuilder]::new()
            while (($byte = $reader.ReadByte()) -ne 0) {
                if ($name.Length -ge 260 -or $byte -lt 32 -or $byte -gt 126) { throw '无效的 PE 导入名称。' }
                [void]$name.Append([char]$byte)
            }
            if (!$name.Length) { throw '无效的 PE 导入名称。' }
            $imports += $name.ToString()
        }
        if (!$terminated) { throw 'PE 导入表缺少终止项。' }
    }
    if (!$imports.Count) { throw 'PE 导入表为空，无法核对发行依赖。' }
    $imports = @($imports | Sort-Object -Unique)
    $runtimeDependencies = @($imports | Where-Object { $_ -match '^(?:(?:vcruntime|msvcp|msvcr|concrt|vcomp|vccorlib|mfc|mfcm)\d.*|ucrtbased)\.dll$' })
    if ($runtimeDependencies) { throw ("发行程序仍依赖 Visual C++ Redistributable：" + ($runtimeDependencies -join ', ')) }
    Write-Host "Windows x64 PE 导入检查通过：$($imports -join ', ')"
} finally { $reader.Dispose() }
