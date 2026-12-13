@echo off
setlocal
set "BUILD_PROFILE=release"
call "%~dp0build-win-ex.bat" %*
endlocal
