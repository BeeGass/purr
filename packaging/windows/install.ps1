# Installs purr on Windows: purr itself in the Windows Subsystem for Linux (WSL 2), where jobs run,
# and purr.exe, sbatch.exe, squeue.exe and so on, which call it from any Windows shell.
#
#   powershell -ExecutionPolicy Bypass -File install.ps1 [-Service] [-Distro Ubuntu] [-Uninstall]
#
# With -Service the Linux side runs a cluster of one machine from now on. Without it only the
# program is there, for example to submit jobs to a cluster elsewhere. -Uninstall removes the
# Windows shims and User Path entry cleanly.
param(
    [string]$Version = "0.2.2",
    [string]$Distro = "",
    [switch]$Service,
    [switch]$Uninstall
)
$ErrorActionPreference = "Stop"
$repository = "https://github.com/BeeGass/purr"
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$there = Join-Path $env:LOCALAPPDATA "Programs\purr"

if ($Uninstall) {
    if (Test-Path $there) {
        Get-ChildItem -Path $there -Filter "*.exe" -ErrorAction SilentlyContinue | Remove-Item -Force
        Remove-Item -Path $there -Force -ErrorAction SilentlyContinue
    }
    $curPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($curPath) {
        $filtered = (($curPath -split ";") | Where-Object { $_ -and ($_ -ne $there) }) -join ";"
        [Environment]::SetEnvironmentVariable("Path", $filtered, "User")
    }
    Write-Host "Removed purr Windows shims from $there."
    exit 0
}
$linux = @()
if ($Distro) { $linux += @("--distribution", $Distro) }

if (-not (Get-Command wsl.exe -ErrorAction SilentlyContinue)) {
    throw "purr needs the Windows Subsystem for Linux: run 'wsl --install', restart, and try again."
}
wsl.exe @linux --exec true
if ($LASTEXITCODE -ne 0) {
    throw "There is no Linux distribution yet: run 'wsl --install', restart, and try again."
}

Write-Host "Installing purr $Version in Linux"
$script = "/tmp/purr-install.sh"
wsl.exe @linux --user root --exec curl -fsSL -o $script "$repository/raw/v$Version/install.sh"
if ($LASTEXITCODE -ne 0) { throw "The download failed." }
wsl.exe @linux --user root --exec env VERSION=$Version PREFIX=/usr/local sh $script
if ($LASTEXITCODE -ne 0) { throw "The installation in Linux failed." }
# Scripts of jobs call sbatch, srun and the others there, unless those of a Slurm are installed.
wsl.exe @linux --user root --exec sh -c "command -v sbatch > /dev/null || /usr/local/bin/purr links /usr/local/bin"
if ($Service) {
    wsl.exe @linux --user root --exec systemctl enable --now purr
    if ($LASTEXITCODE -ne 0) {
        throw "The service did not start. It needs systemd: put '[boot]' and 'systemd=true' into /etc/wsl.conf, run 'wsl --shutdown', and try again."
    }
}

Write-Host "Installing the commands in $there"
New-Item -ItemType Directory -Force $there | Out-Null
foreach ($name in "purr", "sacct", "sacctmgr", "salloc", "sattach", "sbatch", "sbcast", "scancel", "scontrol", "scrontab", "sdebug", "sdiag", "sinfo", "slurmrestd", "sprio", "squeue", "sreport", "sshare", "srun", "sstat", "strigger") {
    Copy-Item -Force (Join-Path $here "purr.exe") (Join-Path $there "$name.exe")
}
$path = [Environment]::GetEnvironmentVariable("Path", "User")
if (($path -split ";") -notcontains $there) {
    [Environment]::SetEnvironmentVariable("Path", "$path;$there", "User")
    Write-Host "Added to your Path; open a new window to use it."
}
if ($Distro) {
    $env:PURR_DISTRO = $Distro
    [Environment]::SetEnvironmentVariable("PURR_DISTRO", $Distro, "User")
}
& (Join-Path $there "purr.exe") version
if ($LASTEXITCODE -ne 0) { throw "The Windows launcher could not reach purr in WSL." }
Write-Host "Tip: enable PowerShell tab-completion with: purr completions powershell >> `$PROFILE"
