@echo off
setlocal DisableDelayedExpansion
title Open Remote Desktop setup

rem Double-click to check and set up everything ORD needs on this PC.

set "ord=%~dp0ord.exe"
if not exist "%ord%" set "ord=%~dp0target\release\ord.exe"
if not exist "%ord%" (
    echo ORD could not find ord.exe. Put ord.exe next to this file and try again.
    pause
    exit /b 1
)

call :use_gstreamer
"%ord%" --version >nul 2>&1
if not "%errorlevel%"=="0" goto :install_gstreamer

:configure
"%ord%" config
set "result=%errorlevel%"
echo.
if "%result%"=="0" echo Setup finished. Open a new Command Prompt and run ord to open ORD.
if not "%result%"=="0" echo Fix the items marked FAIL above, then double-click this file again.
pause
exit /b %result%

:install_gstreamer
echo ORD cannot start because the GStreamer runtime is missing.
where winget >nul 2>&1
if not "%errorlevel%"=="0" goto :manual_gstreamer
choice /c YN /m "Install GStreamer now"
if errorlevel 2 goto :manual_gstreamer
winget install --exact --id gstreamerproject.gstreamer --accept-package-agreements --accept-source-agreements
call :use_gstreamer
"%ord%" --version >nul 2>&1
if "%errorlevel%"=="0" goto :configure
echo.
echo GStreamer is installed, but ORD still cannot start.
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
rem reloads the Path. `ord config` then saves it for Chrome and shortcuts.
:use_gstreamer
set "gst="
for /f "tokens=2,*" %%a in ('reg query "HKCU\Environment" /v GSTREAMER_1_0_ROOT_MSVC_X86_64 2^>nul ^| find "REG_"') do set "gst=%%b"
if not defined gst for /f "tokens=2,*" %%a in ('reg query "HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment" /v GSTREAMER_1_0_ROOT_MSVC_X86_64 2^>nul ^| find "REG_"') do set "gst=%%b"
if not defined gst if exist "%ProgramFiles%\gstreamer\1.0\msvc_x86_64\bin\gstreamer-1.0-0.dll" set "gst=%ProgramFiles%\gstreamer\1.0\msvc_x86_64"
if not defined gst if exist "C:\gstreamer\1.0\msvc_x86_64\bin\gstreamer-1.0-0.dll" set "gst=C:\gstreamer\1.0\msvc_x86_64"
if defined gst set "PATH=%gst%\bin;%PATH%"
exit /b 0
