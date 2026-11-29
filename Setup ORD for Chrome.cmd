@echo off
setlocal DisableDelayedExpansion

if not exist "%~dp0chrome-extension\manifest.json" (
    echo The chrome-extension folder is missing. Extract the full ORD folder and try again.
    pause
    exit /b 1
)

set "ord=%~dp0ord.exe"
if not exist "%ord%" set "ord=%~dp0target\release\ord.exe"
if not exist "%ord%" (
    echo ORD could not find ord.exe. Put ord.exe next to this setup file and try again.
    pause
    exit /b 1
)

"%ord%" chrome install
if errorlevel 1 (
    echo.
    echo Setup could not register ORD with Chrome. Check the error above.
    echo If Windows reports a missing GStreamer DLL, install the 64-bit GStreamer runtime and try again.
    pause
    exit /b 1
)

echo.
echo In Chrome:
echo   1. Turn on Developer mode.
echo   2. Click Load unpacked and select this folder:
echo      "%~dp0chrome-extension"
echo   3. Open Open Remote Desktop from the Extensions menu.
echo.
start "" chrome.exe "chrome://extensions"
if errorlevel 1 echo Open Chrome and enter chrome://extensions in the address bar.
pause
