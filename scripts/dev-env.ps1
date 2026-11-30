# Sets the environment required to build/run the FFmpeg + Vulkan features.
# Dot-source it so the variables stay in the current shell:
#
#   . .\scripts\dev-env.ps1
#
# Override the detected paths by setting VCPKG_ROOT / LIBCLANG_PATH before
# dot-sourcing this file.

$ErrorActionPreference = "Stop"

$vcpkgRoot = $env:VCPKG_ROOT
if (-not $vcpkgRoot) {
    $candidate = Join-Path $env:USERPROFILE "vcpkg"
    if (Test-Path -LiteralPath $candidate) {
        $vcpkgRoot = $candidate
    }
}

if (-not $vcpkgRoot -or -not (Test-Path -LiteralPath $vcpkgRoot)) {
    Write-Warning "vcpkg not found. Set VCPKG_ROOT or install vcpkg first."
} else {
    $env:VCPKG_ROOT = $vcpkgRoot
    $env:PKG_CONFIG_PATH = @(
        (Join-Path $vcpkgRoot "installed\x64-windows\lib\pkgconfig"),
        (Join-Path $vcpkgRoot "installed\x64-windows\debug\lib\pkgconfig")
    ) -join ";"

    $vcpkgBin = Join-Path $vcpkgRoot "installed\x64-windows\bin"
    if (Test-Path -LiteralPath $vcpkgBin) {
        $env:PATH = "$vcpkgBin;$env:PATH"
    }

    Write-Host "VCPKG_ROOT       = $env:VCPKG_ROOT"
    Write-Host "PKG_CONFIG_PATH  = $env:PKG_CONFIG_PATH"
}

$libclangPath = $env:LIBCLANG_PATH
if (-not $libclangPath) {
    foreach ($candidate in @(
        (Join-Path $env:ProgramFiles "LLVM\bin"),
        "C:\Program Files\Microsoft Visual Studio\2022\BuildTools\VC\Tools\Llvm\x64\bin",
        "C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Tools\Llvm\x64\bin"
    )) {
        if (Test-Path -LiteralPath (Join-Path $candidate "libclang.dll")) {
            $libclangPath = $candidate
            break
        }
    }
}

if ($libclangPath -and (Test-Path -LiteralPath $libclangPath)) {
    $env:LIBCLANG_PATH = $libclangPath
    $env:PATH = "$libclangPath;$env:PATH"
    Write-Host "LIBCLANG_PATH    = $env:LIBCLANG_PATH"
} else {
    Write-Warning "libclang.dll not found. Install LLVM and set LIBCLANG_PATH."
}

Write-Host ""
Write-Host 'Try: cargo run --release --features "ffmpeg audio vulkan" -- <media-file>'
