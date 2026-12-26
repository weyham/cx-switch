[CmdletBinding()]
param([switch]$SkipChecks, [switch]$SingleJob, [string]$OutputDirectory = "", [string]$FromBuild = "")
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "common.ps1")
$root = Get-HalcyonRoot
Push-Location $root
try {
    Assert-HalcyonBuildSecrets
    $version = Assert-HalcyonVersionConsistency
    if (-not $SkipChecks) { & (Join-Path $PSScriptRoot "check.ps1") }
    if ($FromBuild) {
        # H2：一次构建、多通道打包。复用统一构建产物，保证与 portable/Velopack 里的 cx-switch.exe 逐字节相同。
        $build = (Resolve-Path -LiteralPath $FromBuild).Path
        Write-Host "Reusing existing build output: $build"
    } else {
        $target = Join-Path $root "target\update-package"
        $env:CARGO_TARGET_DIR = $target
        if ($SingleJob) { $env:CARGO_BUILD_JOBS = "1" }
        # MSVC link.exe /Brepro：确定性输出（PE 时间戳由内容哈希派生），保证可复现构建
        $env:RUSTFLAGS = "-C link-arg=/Brepro"
        npm --prefix ui run build
        if ($LASTEXITCODE -ne 0) { throw "UI build failed" }
        cargo build --release -p halcyon-app --features custom-protocol
        if ($LASTEXITCODE -ne 0) { throw "Codex Switch release build failed" }
        cargo build --release -p halcyon-updater
        if ($LASTEXITCODE -ne 0) { throw "Updater release build failed" }
        $build = Join-Path $target "release"
    }
    $exe = Join-Path $build "cx-switch.exe"
    $helper = Join-Path $build "cx-switch-updater.exe"
    if (-not (Test-Path -LiteralPath $exe)) { throw "cx-switch.exe not found" }
    if (-not (Test-Path -LiteralPath $helper)) { throw "cx-switch-updater.exe not found" }
    if (-not $OutputDirectory) { $OutputDirectory = Join-Path $root "dist\cx-switch-v$version-windows-x64-update" }
    if (Test-Path -LiteralPath $OutputDirectory) { throw "Output directory already exists: $OutputDirectory" }
    New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
    Copy-Item -LiteralPath $exe -Destination (Join-Path $OutputDirectory "cx-switch.exe")
    Copy-Item -LiteralPath $helper -Destination (Join-Path $OutputDirectory "cx-switch-updater.exe")
    Write-Utf8File (Join-Path $OutputDirectory "VERSION.txt") "$version`r`n"
    $zip = "$OutputDirectory.zip"
    Compress-Archive -Path (Join-Path $OutputDirectory "*") -DestinationPath $zip
    $hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    Write-Utf8File "$zip.sha256" "$hash  $([IO.Path]::GetFileName($zip))`r`n"
    Write-Host "Update archive: $zip"
}
finally { Pop-Location }
