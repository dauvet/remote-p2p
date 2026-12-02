#Requires -RunAsAdministrator
$ErrorActionPreference = "SilentlyContinue"

Write-Host "Stopping and removing P2PRemoteService..." -ForegroundColor Cyan
sc.exe stop P2PRemoteService
Start-Sleep -Seconds 1
sc.exe delete P2PRemoteService
netsh advfirewall firewall delete rule name="P2P Remote Service" | Out-Null

$InstallDir = "C:\Program Files\P2P Remote"
if (Test-Path $InstallDir) {
  Remove-Item -Path $InstallDir -Recurse -Force
}

Write-Host "P2PRemoteService uninstalled." -ForegroundColor Green
