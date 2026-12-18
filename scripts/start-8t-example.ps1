<#
.SYNOPSIS
    Example launcher for accelerating an 8TB Helium HDD with TurboDisk.
    Edit $DiskNumber and $L2CacheDir before running as Administrator.
#>

$DiskNumber = 1                     # Run `.\turbodisk.exe list` first to confirm your 8TB HDD number!
$L1RamMiB   = 4096                  # 4 GiB RAM L1 cache (S3-FIFO)
$L2CacheDir = "C:\TurboDiskCache"   # MUST be on an SSD, NOT on the 8TB HDD!
$L2SizeMiB  = 65536                 # 64 GiB SSD L2 cache
$BlockKiB   = 64                    # 64 KiB block size (optimal for 8TB+ helium CMR HDD)

$exe = Join-Path (Split-Path -Parent $PSScriptRoot) "turbodisk.exe"
if (-not (Test-Path $exe)) {
    Write-Host "[ERROR] turbodisk.exe not found at $exe" -ForegroundColor Red
    exit 1
}

& $exe start `
    --disk $DiskNumber `
    --l1-mib $L1RamMiB `
    --l2-dir $L2CacheDir `
    --l2-mib $L2SizeMiB `
    --block-kib $BlockKiB `
    --frontend auto `
    --threads 16
