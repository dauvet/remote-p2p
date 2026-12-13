@echo off
setlocal EnableDelayedExpansion

echo ==================================================
echo   P2P Remote - Clean ^& Build Portable Windows EXE
echo ==================================================

cd /d "%~dp0"
set "ROOT_DIR=%CD%"
set "OUT_DIR=%ROOT_DIR%\win"
if not defined BUILD_PROFILE set "BUILD_PROFILE=release-fast"
if /I "%BUILD_PROFILE%"=="release" (
    set "CARGO_PROFILE_ARGS=--release"
    set "BIN_SRC=%ROOT_DIR%\apps\p2pkm-ui\src-tauri\target\release\p2premote-ui.exe"
) else (
    set "CARGO_PROFILE_ARGS=--profile %BUILD_PROFILE%"
    set "BIN_SRC=%ROOT_DIR%\apps\p2pkm-ui\src-tauri\target\%BUILD_PROFILE%\p2premote-ui.exe"
)
set "BIN_DST=%OUT_DIR%\p2premote-ui.exe"
set "UNINSTALL_PS1=%ROOT_DIR%\scripts\uninstall-service.ps1"

echo.
echo [1/4] Checking background Windows service (P2PRemoteService)...
sc query "P2PRemoteService" >nul 2>&1
if not %errorlevel%==0 goto :no_service

echo   - Found P2PRemoteService. Stopping and uninstalling...
net session >nul 2>&1
if %errorlevel%==0 goto :uninstall_direct

echo   - Requesting Administrator elevation to uninstall P2PRemoteService...
if exist "%UNINSTALL_PS1%" (
    powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process powershell.exe -Verb RunAs -Wait -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File','%UNINSTALL_PS1%'"
) else (
    powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process cmd.exe -Verb RunAs -Wait -ArgumentList '/c','sc stop P2PRemoteService & timeout /t 2 /nobreak >nul & sc delete P2PRemoteService & netsh advfirewall firewall delete rule name=\"P2P Remote Service\" & rmdir /s /q \"C:\Program Files\P2P Remote\"'"
)
goto :verify_service

:uninstall_direct
sc stop "P2PRemoteService" >nul 2>&1
timeout /t 2 /nobreak >nul
sc delete "P2PRemoteService" >nul 2>&1
netsh advfirewall firewall delete rule name="P2P Remote Service" >nul 2>&1
if exist "C:\Program Files\P2P Remote" rmdir /s /q "C:\Program Files\P2P Remote" >nul 2>&1

:verify_service
timeout /t 1 /nobreak >nul
sc query "P2PRemoteService" >nul 2>&1
if %errorlevel%==0 (
    echo   [WARN] P2PRemoteService is still marked for deletion or could not be removed.
) else (
    echo   - P2PRemoteService uninstalled successfully.
)
goto :step2

:no_service
echo   - P2PRemoteService is not installed.

:step2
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
echo [3/4] Building portable binary (p2premote-ui.exe) [profile: %BUILD_PROFILE%]...
cargo build %CARGO_PROFILE_ARGS% --manifest-path "apps/p2pkm-ui/src-tauri/Cargo.toml"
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
echo [4/4] Packaging clean portable folder in %OUT_DIR%...
if not exist "%OUT_DIR%" mkdir "%OUT_DIR%"
if exist "%OUT_DIR%\release" rmdir /s /q "%OUT_DIR%\release" >nul 2>&1
if exist "%OUT_DIR%\.rustc_info.json" del /f /q "%OUT_DIR%\.rustc_info.json" >nul 2>&1
if exist "%OUT_DIR%\CACHEDIR.TAG" del /f /q "%OUT_DIR%\CACHEDIR.TAG" >nul 2>&1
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
echo [SUCCESS] Portable Windows folder ready!
echo Folder: %OUT_DIR%
echo Binary: %BIN_DST%
echo Config: %OUT_DIR%\config.json (auto-created on first run)
echo ==================================================
echo.
pause
endlocal
