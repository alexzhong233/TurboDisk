<#
.SYNOPSIS
    Check Windows compatibility and install / configure the signed WNBD driver for TurboDisk.
.DESCRIPTION
    WNBD (Windows Network Block Device) provides a Microsoft WHQL-signed Storport miniport
    driver bundled inside the official Cloudbase Ceph for Windows MSI.
    Requires Windows 10 1809 (Build 17763) / Windows Server 2019 or newer.
#>

$ErrorActionPreference = "Stop"

# 1. Require Administrator
$isAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    Write-Host "[ERROR] Please run this script in an elevated (Administrator) PowerShell." -ForegroundColor Red
    exit 1
}

# 2. Check Windows Build >= 17763
$build = [System.Environment]::OSVersion.Version.Build
Write-Host "[INFO] Windows Build: $build"
if ($build -lt 17763) {
    Write-Host "[WARN] WNBD requires Windows 10 1809 (Build 17763) or newer." -ForegroundColor Yellow
    Write-Host "[INFO] You can still run TurboDisk using the built-in loopback iSCSI fallback:" -ForegroundColor Cyan
    Write-Host "       turbodisk.exe start --disk <N> --frontend iscsi"
    exit 0
}

# 3. Check if libwnbd.dll is already present in Ceph\bin or current directory
$cephDll = Join-Path $env:ProgramFiles "Ceph\bin\libwnbd.dll"
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$rootDir = Split-Path -Parent $scriptDir
$localDll = Join-Path $rootDir "libwnbd.dll"

if (Test-Path $cephDll) {
    Write-Host "[OK] Found signed WNBD library at: $cephDll" -ForegroundColor Green
    if (-not (Test-Path $localDll)) {
        Copy-Item -Path $cephDll -Destination $localDll -Force
        Write-Host "[OK] Copied libwnbd.dll next to turbodisk.exe -> $localDll" -ForegroundColor Green
    }
    Write-Host "[DONE] WNBD is ready! Run: .\turbodisk.exe doctor" -ForegroundColor Green
    exit 0
}

Write-Host "[INFO] Signed WNBD driver not detected yet." -ForegroundColor Yellow
Write-Host ""
Write-Host "Please download and install the official WHQL-signed Ceph for Windows MSI (includes wnbd.sys + libwnbd.dll):"
Write-Host "  https://cloudbase.it/ceph-for-windows/" -ForegroundColor Cyan
Write-Host ""
Write-Host "During installation, you only need the WNBD driver component."
Write-Host "After installing, re-run this script to verify and copy libwnbd.dll."

$open = Read-Host "Open download page in browser now? [Y/n]"
if ($open -eq "" -or $open -match "^[Yy]") {
    Start-Process "https://cloudbase.it/ceph-for-windows/"
}
