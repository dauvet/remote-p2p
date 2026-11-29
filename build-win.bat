```bat
@echo off
setlocal

echo ========================================
echo Building P2PKM UI - Windows Release
echo ========================================

cd /d "%~dp0"

if not exist "win" mkdir "win"

cargo build --release --manifest-path "apps/p2pkm-ui/src-tauri/Cargo.toml" --target-dir win

if errorlevel 1 (
    echo.
    echo [ERROR] Build failed!
    exit /b 1
)

echo.
echo [SUCCESS] Build completed!
echo Output:
echo win\release\

pause
endlocal
```