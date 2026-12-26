#requires -Version 7.0
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$bundleDir = Join-Path $repoRoot 'src-tauri/target/release/bundle/nsis'
$releasesDir = Join-Path $repoRoot 'releases'
$config = Get-Content -Raw -LiteralPath (Join-Path $repoRoot 'src-tauri/tauri.conf.json') | ConvertFrom-Json
$version = $config.version
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw '版本号格式无效，未归档或删除任何文件' }
$currentDir = Join-Path $releasesDir "v$version"
$installer = "Harness_${version}_x64-setup.exe"
$updater = "Harness_${version}_x64-setup.nsis.zip"
$signature = "$updater.sig"

# Fail before moving anything if the signed build is incomplete.
foreach ($name in @($installer, $updater, $signature)) {
    if (-not (Test-Path -LiteralPath (Join-Path $bundleDir $name) -PathType Leaf) -and
        -not (Test-Path -LiteralPath (Join-Path $currentDir $name) -PathType Leaf)) {
        throw "缺少构建产物：$name，未归档或删除任何文件"
    }
}

function Assert-Directory([string]$path) {
    $absolute = [IO.Path]::GetFullPath($path)
    if ($absolute -ne $repoRoot -and
        -not $absolute.StartsWith($repoRoot + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) {
        throw "路径越出项目：$absolute"
    }
    if (Test-Path -LiteralPath $absolute) {
        if ((Get-Item -LiteralPath $absolute).Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "拒绝操作链接目录：$absolute"
        }
    }
}

Assert-Directory $releasesDir
Assert-Directory $bundleDir
Assert-Directory $currentDir
$apkName = "Harness_${version}_android.apk"
$apkPath = Join-Path $currentDir $apkName
if (!(Test-Path -LiteralPath $apkPath -PathType Leaf) -or (Get-Item -LiteralPath $apkPath).Length -eq 0) {
    throw "缺少 Android 安装包 $apkPath，请先归档 APK 再生成双端清单"
}
$plan = @()
foreach ($dir in @($repoRoot, $bundleDir)) {
    foreach ($file in Get-ChildItem -LiteralPath $dir -File) {
        $artifactVersion = $null
        if ($file.Name -match '^relay-harness-v(?<v>\d+\.\d+\.\d+)-windows-x64(?:-setup\.exe|\.zip)$' -or
            $file.Name -match '^Harness_(?<v>\d+\.\d+\.\d+)_x64-setup(?:\.exe(?:\.sig)?|\.nsis\.zip(?:\.sig)?)$') {
            $artifactVersion = $Matches.v
        } elseif ($dir -eq $repoRoot -and $file.Name -eq 'harness.exe') {
            $artifactVersion = $file.VersionInfo.ProductVersion
            if ($artifactVersion -notmatch '^\d+\.\d+\.\d+$') { throw '根目录 harness.exe 版本未知，停止归档' }
        } else {
            continue
        }
        $destDir = Join-Path $releasesDir "v$artifactVersion"
        Assert-Directory $destDir
        $dest = Join-Path $destDir $file.Name
        $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file.FullName).Hash
        if (Test-Path -LiteralPath $dest) {
            if ((Get-FileHash -Algorithm SHA256 -LiteralPath $dest).Hash -ne $hash) {
                throw "历史产物同名但哈希不同，停止：$dest"
            }
        }
        $plan += [pscustomobject]@{ Source = $file.FullName; Directory = $destDir; Destination = $dest; Hash = $hash }
    }
}

foreach ($item in $plan) {
    # Only the two explicitly named source directories may lose an artifact.
    $source = (Resolve-Path -LiteralPath $item.Source).Path
    if ([IO.Path]::GetDirectoryName($source) -notin @($repoRoot, $bundleDir)) { throw "拒绝清理：$source" }
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $source).Hash -ne $item.Hash) { throw "产物在归档前发生变化：$source" }
    Assert-Directory $item.Directory
    New-Item -ItemType Directory -Path $item.Directory -Force | Out-Null
    $duplicate = Get-ChildItem -LiteralPath $item.Directory -File | Where-Object {
        $_.Length -eq (Get-Item -LiteralPath $source).Length -and
        (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash -eq $item.Hash
    } | Select-Object -First 1
    if ($duplicate) {
        Remove-Item -LiteralPath $source
        Write-Output "已清理相同副本：$source（归档：$($duplicate.FullName)）"
    } else {
        Move-Item -LiteralPath $source -Destination $item.Destination
        if ((Get-FileHash -Algorithm SHA256 -LiteralPath $item.Destination).Hash -ne $item.Hash) {
            throw "归档后哈希不符：$($item.Destination)"
        }
        Write-Output "已归档：$source -> $($item.Destination)"
    }
}

$sig = (Get-Content -Raw -LiteralPath (Join-Path $currentDir $signature)).Trim()
if ([string]::IsNullOrWhiteSpace($sig)) { throw '更新签名为空，停止生成 latest.json' }
$manifest = [ordered]@{
    version = $version
    notes = "Harness v$version"
    platforms = [ordered]@{ 'windows-x86_64' = [ordered]@{
        url = "https://github.com/zcxzzz188/relay-harness/releases/download/v$version/$updater"
        signature = $sig
    } }
}
$manifest.android = [ordered]@{
    url = "https://github.com/zcxzzz188/relay-harness/releases/download/v$version/$apkName"
    size = (Get-Item -LiteralPath $apkPath).Length
    digest = "sha256:" + (Get-FileHash -LiteralPath $apkPath -Algorithm SHA256).Hash.ToLowerInvariant()
}
$manifest = $manifest | ConvertTo-Json -Depth 5
[IO.File]::WriteAllText((Join-Path $currentDir 'latest.json'), $manifest + "`n", [Text.UTF8Encoding]::new($false))
foreach ($name in @($installer, $updater, $signature, 'latest.json')) {
    $file = Get-Item -LiteralPath (Join-Path $currentDir $name)
    if ($file.Length -eq 0) { throw "归档文件为空：$name" }
    Write-Output "$($file.FullName) ($($file.Length) bytes)"
}
