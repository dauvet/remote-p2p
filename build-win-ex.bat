@echo off
setlocal EnableDelayedExpansion

echo ==================================================
echo   P2P Remote - Clean ^& Build Portable Windows EXE
echo ==================================================

cd /d "%~dp0"
set "ROOT_DIR=%CD%"
set "OUT_DIR=%ROOT_DIR%\win"
set "BIN_SRC=%ROOT_DIR%\apps\p2pkm-ui\src-tauri\target\release\p2premote-ui.exe"
set "BIN_DST=%OUT_DIR%\p2premote-ui.exe"

echo.
echo [1/4] Checking background Windows service (P2PRemoteService)...
sc query "P2PRemoteService" >nul 2>&1
if %errorlevel%==0 (
    echo   - Found P2PRemoteService. Stopping and uninstalling...
    net session >nul 2>&1
    if %errorlevel%==0 (
        sc stop "P2PRemoteService" >nul 2>&1
        timeout /t 2 /nobreak >nul
        sc delete "P2PRemoteService" >nul 2>&1
        netsh advfirewall firewall delete rule name="P2P Remote Service" >nul 2>&1
        if exist "C:\Program Files\P2P Remote" (
            rmdir /s /q "C:\Program Files\P2P Remote" >nul 2>&1
        )
    ) else (
        echo   - Requesting Administrator elevation to uninstall P2PRemoteService...
        powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath 'powershell.exe' -Verb RunAs -Wait -ArgumentList '-NoProfile -ExecutionPolicy Bypass -Command \"sc.exe stop P2PRemoteService; Start-Sleep -Seconds 2; sc.exe delete P2PRemoteService; netsh advfirewall firewall delete rule name=''P2P Remote Service''; if (Test-Path ''C:\Program Files\P2P Remote'') { Remove-Item -Path ''C:\Program Files\P2P Remote'' -Recurse -Force }\"'"
    )
    timeout /t 1 /nobreak >nul
    sc query "P2PRemoteService" >nul 2>&1
    if %errorlevel%==0 (
        echo   [WARN] P2PRemoteService is still marked for deletion or could not be removed.
    ) else (
        echo   - P2PRemoteService uninstalled successfully.
    )
) else (
    echo   - P2PRemoteService is not installed.
)

echo.
echo [2/4] Checking and stopping running app / daemon processes...
for %%P in (p2premote-ui.exe p2premote-daemon.exe p2premote-service.exe p2pkm-ui.exe p2pkm-daemon.exe) do (
    tasklist /FI "IMAGENAME eq %%P" 2>nul | find /I "%%P" >nul
    if not errorlevel 1 (
        echo   - Killing %%P...
        taskkill /F /T /IM "%%P" >nul 2>&1
    )
)
timeout /t 1 /nobreak >nul

echo.
echo [3/4] Building portable release binary (p2premote-ui.exe)...
cargo build --release --manifest-path "apps/p2pkm-ui/src-tauri/Cargo.toml"
if errorlevel 1 (
    echo.
    echo [ERROR] Cargo build failed!
    pause
    exit /b 1
)

if not exist "%BIN_SRC%" (
    echo.
    echo [ERROR] Built executable not found at: %BIN_SRC%
    pause
    exit /b 1
)

echo.
echo [4/4] Copying portable EXE to %OUT_DIR%...
if not exist "%OUT_DIR%" mkdir "%OUT_DIR%"
if exist "%BIN_DST%" del /f /q "%BIN_DST%" >nul 2>&1
copy /Y "%BIN_SRC%" "%BIN_DST%" >nul
if errorlevel 1 (
    echo.
    echo [ERROR] Failed to copy executable to %BIN_DST% (file may be locked).
    pause
    exit /b 1
)

echo.
echo ==================================================
echo [SUCCESS] Portable Windows build completed!
echo Output: %BIN_DST%
echo ==================================================
echo.
pause
endlocal
