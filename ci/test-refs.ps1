# Hosted-runner fixture. Only initialize the brand-new VHD resolved by its exact file path.
param([ValidateSet(4096, 65536)][int]$Cluster = 4096)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or -not $env:RUNNER_TEMP) { throw 'For disposable GitHub runners only.' }
$id = [guid]::NewGuid()
$vhd = Join-Path $env:RUNNER_TEMP "fclones-$id.vhdx"
$dp = Join-Path $env:RUNNER_TEMP "fclones-$id.txt"
try {
    @("create vdisk file=`"$vhd`" maximum=10240 type=expandable", "select vdisk file=`"$vhd`"", 'attach vdisk') | Set-Content $dp -Encoding Ascii
    diskpart.exe /s $dp
    if ($LASTEXITCODE -ne 0) { throw 'VHD creation failed' }
    $image = Get-DiskImage -ImagePath $vhd
    if (!$image.Attached -or $image.ImagePath -ne $vhd) { throw 'Unexpected disk image' }
    $disks = @($image | Get-Disk)
    if ($disks.Count -ne 1 -or $disks[0].PartitionStyle -ne 'RAW' -or $disks[0].IsBoot -or $disks[0].IsSystem) { throw 'Not a new empty test VHD' }
    $disk = $disks[0] | Initialize-Disk -PartitionStyle GPT -PassThru
    $part = $disk | New-Partition -Size 6500MB -AssignDriveLetter
    $part2 = $disk | New-Partition -UseMaximumSize -AssignDriveLetter
    $vol2 = $part2 | Format-Volume -FileSystem ReFS -AllocationUnitSize $Cluster -NewFileSystemLabel 'fclones-other' -Confirm:$false
    if ($vol2.FileSystemType -ne 'ReFS' -or !$vol2.DriveLetter) { throw 'Unexpected second test volume' }
    $env:FCLONES_REFS_SECOND_DIR = "$($vol2.DriveLetter):\"
    $vol = $part | Format-Volume -FileSystem ReFS -AllocationUnitSize $Cluster -NewFileSystemLabel 'fclones-test' -Confirm:$false
    if ($vol.FileSystemType -ne 'ReFS' -or $vol.AllocationUnitSize -ne $Cluster) { throw 'Unexpected test volume' }
    $env:FCLONES_REFS_TEST_DIR = "$($vol.DriveLetter):\"
    cargo test --release --locked -p fclones --test refs_cli -- --ignored --test-threads=1 --nocapture
    if ($LASTEXITCODE -ne 0) { throw 'Windows CLI integration tests failed' }
} finally {
    Remove-Item Env:\FCLONES_REFS_TEST_DIR -ErrorAction SilentlyContinue
    Remove-Item Env:\FCLONES_REFS_SECOND_DIR -ErrorAction SilentlyContinue
    if (Test-Path $vhd) {
        $image = Get-DiskImage -ImagePath $vhd
        if ($image.Attached) { Dismount-DiskImage -ImagePath $vhd }
        Remove-Item -LiteralPath $vhd
    }
    Remove-Item -LiteralPath $dp -ErrorAction SilentlyContinue
}
