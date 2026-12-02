#Requires -RunAsAdministrator
$ErrorActionPreference = "Stop"

$RootDir = Split-Path -Parent $PSScriptRoot
Set-Location $RootDir

Write-Host "1. Building p2premote-service and p2premote-daemon (release)..." -ForegroundColor Cyan
cargo build --release -p p2premote-service -p p2pkm-daemon

$InstallDir = "C:\Program Files\P2P Remote"
New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null

# Stop existing service if running
sc.exe stop P2PRemoteService 2>$null | Out-Null
Start-Sleep -Milliseconds 800
sc.exe delete P2PRemoteService 2>$null | Out-Null
Start-Sleep -Milliseconds 500

Write-Host "2. Installing binaries to $InstallDir..." -ForegroundColor Cyan
Copy-Item -Path "$RootDir\target\release\p2premote-service.exe" -Destination "$InstallDir\p2premote-service.exe" -Force
Copy-Item -Path "$RootDir\target\release\p2premote-daemon.exe" -Destination "$InstallDir\p2premote-daemon.exe" -Force

Write-Host "3. Registering Windows SYSTEM Service (P2PRemoteService)..." -ForegroundColor Cyan
sc.exe create P2PRemoteService binPath= "`"$InstallDir\p2premote-service.exe`"" start= auto obj= LocalSystem DisplayName= "P2P Remote System Service"
sc.exe description P2PRemoteService "Enables P2P Remote mouse/keyboard control on Windows Lock Screen, Login Screen, and UAC prompts."

# Open Windows Firewall for QUIC (UDP 51999) and mDNS (UDP 5353)
netsh advfirewall firewall delete rule name="P2P Remote Service" 2>$null | Out-Null
netsh advfirewall firewall add rule name="P2P Remote Service" dir=in action=allow program="$InstallDir\p2premote-daemon.exe" enable=yes profile=private,domain | Out-Null

Write-Host "4. Starting P2PRemoteService..." -ForegroundColor Cyan
sc.exe start P2PRemoteService

Write-Host ""
Write-Host "P2P Remote SYSTEM Service installed and running!" -ForegroundColor Green
Write-Host "Web Control Center: http://127.0.0.1:51998" -ForegroundColor Yellow
Write-Host "Service log: C:\ProgramData\p2premote\service.log" -ForegroundColor Gray
