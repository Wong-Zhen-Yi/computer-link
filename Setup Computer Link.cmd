@echo off
setlocal DisableDelayedExpansion
title Computer Link setup

rem Double-click to check and set up everything Computer Link needs on this PC.

set "app=%~dp0computer-link.exe"
if not exist "%app%" set "app=%~dp0target\release\computer-link.exe"
if not exist "%app%" (
    echo Computer Link could not find computer-link.exe. Put computer-link.exe next to this file and try again.
    pause
    exit /b 1
)

call :use_gstreamer
"%app%" --version >nul 2>&1
if not "%errorlevel%"=="0" goto :install_gstreamer

:configure
"%app%" config
set "result=%errorlevel%"
echo.
if "%result%"=="0" echo Setup finished. Open a new Command Prompt and run cl to open Computer Link.
if not "%result%"=="0" echo Fix the items marked FAIL above, then double-click this file again.
pause
exit /b %result%

:install_gstreamer
echo Computer Link cannot start because the GStreamer runtime is missing.
where winget >nul 2>&1
if not "%errorlevel%"=="0" goto :manual_gstreamer
choice /c YN /m "Install GStreamer now"
if errorlevel 2 goto :manual_gstreamer
winget install --exact --id gstreamerproject.gstreamer --accept-package-agreements --accept-source-agreements
call :use_gstreamer
"%app%" --version >nul 2>&1
if "%errorlevel%"=="0" goto :configure
echo.
echo GStreamer is installed, but Computer Link still cannot start.
echo Restart Windows, then double-click this file again.
pause
exit /b 1

:manual_gstreamer
echo Install the 64-bit MSVC GStreamer runtime from
echo https://gstreamer.freedesktop.org/download/
echo then double-click this file again.
pause
exit /b 1

rem Puts an installed GStreamer on this window's Path, even before Windows
rem reloads the Path. `computer-link config` then saves it for Chrome and shortcuts.
rem The winget installer puts GStreamer under %LOCALAPPDATA%\Programs for one
rem user, or under Program Files for everyone, and records the folder in the
rem registry. Older installers set GSTREAMER_1_0_ROOT_MSVC_X86_64 instead.
:use_gstreamer
set "gst="
call :gst_from_reg "HKCU\Software\GStreamer1.0\x86_64" InstallDir
call :gst_from_reg "HKLM\SOFTWARE\GStreamer1.0\x86_64" InstallDir
call :gst_from_reg "HKCU\Environment" GSTREAMER_1_0_ROOT_MSVC_X86_64
call :gst_from_reg "HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment" GSTREAMER_1_0_ROOT_MSVC_X86_64
call :gst_try "%LOCALAPPDATA%\Programs\gstreamer\1.0\msvc_x86_64"
call :gst_try "%ProgramFiles%\gstreamer\1.0\msvc_x86_64"
call :gst_try "C:\gstreamer\1.0\msvc_x86_64"
if defined gst set "PATH=%gst%\bin;%PATH%"
exit /b 0

rem Tries the folder stored in registry value %2 of key %1.
:gst_from_reg
if defined gst exit /b 0
for /f "tokens=2,*" %%a in ('reg query "%~1" /v "%~2" 2^>nul ^| "%SystemRoot%\System32\findstr.exe" /c:"REG_"') do call :gst_try "%%b"
exit /b 0

rem Uses folder %1 if it holds the GStreamer runtime.
:gst_try
if defined gst exit /b 0
set "candidate=%~1"
if not defined candidate exit /b 0
if "%candidate:~-1%"=="\" set "candidate=%candidate:~0,-1%"
if exist "%candidate%\bin\gstreamer-1.0-0.dll" set "gst=%candidate%"
exit /b 0
