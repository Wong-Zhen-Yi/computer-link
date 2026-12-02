@echo off
setlocal DisableDelayedExpansion
title Computer Link setup

rem Double-click to check and set up everything Computer Link needs on this PC.
rem
rem With computer-link.exe next to this file, it sets up that copy. Otherwise
rem it builds Computer Link from source first: it installs Git, the Visual
rem Studio C++ build tools, Rust, GStreamer with its development files and
rem pkg-config with winget when they are missing, gets the source from GitHub
rem (or uses the git clone this file is in) and runs cargo. A build from a git
rem clone updates itself later. Tailscale and the Chrome extension are left to
rem you.

set "repo_url=https://github.com/Wong-Zhen-Yi/computer-link.git"
set "app=%~dp0computer-link.exe"
if exist "%app%" goto :have_app
call :build
if errorlevel 1 goto :failed

:have_app
call :use_gstreamer
"%app%" --version >nul 2>&1
if not "%errorlevel%"=="0" goto :install_gstreamer

:configure
"%app%" config
set "result=%errorlevel%"
echo.
if not "%result%"=="0" echo Fix the items marked FAIL above, then double-click this file again.
if not "%result%"=="0" goto :finish
echo Setup finished. Open a new Command Prompt and run cl to open Computer Link.
echo.
echo Left for you:
echo  - Tailscale: install it from https://tailscale.com/download/windows and sign
echo    in with the same user as your other computers.
echo  - Chrome extension (optional): on chrome://extensions turn on Developer mode,
echo    click Load unpacked and select the chrome-extension folder.

:finish
pause
exit /b %result%

:failed
echo.
echo Setup stopped. Fix the problem above, then double-click this file again.
pause
exit /b 1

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

rem Builds Computer Link from source and points app at the result.
:build
echo computer-link.exe isn't next to this file, so setup will build Computer Link
echo from source. It installs what the build needs with winget: Git, the Visual
echo Studio C++ build tools, Rust, GStreamer and pkg-config. The first build can
echo take half an hour, and Windows may ask for administrator permission.
echo.
where winget >nul 2>&1
if errorlevel 1 goto :no_winget
choice /c YN /m "Continue"
if errorlevel 2 exit /b 1
call :need_git
if errorlevel 1 exit /b 1
call :need_msvc
if errorlevel 1 exit /b 1
call :need_rust
if errorlevel 1 exit /b 1
call :need_gstreamer_dev
if errorlevel 1 exit /b 1
call :need_pkg_config
if errorlevel 1 exit /b 1
call :get_source
if errorlevel 1 exit /b 1
echo.
echo Building Computer Link in %src%
pushd "%src%"
cargo build --release
set "built=%errorlevel%"
popd
if not "%built%"=="0" goto :build_failed
set "app=%src%\target\release\computer-link.exe"
if not exist "%app%" goto :build_failed
exit /b 0

:build_failed
echo Computer Link failed to build. See cargo's output above.
exit /b 1

:no_winget
echo winget is missing. Install App Installer from the Microsoft Store, then
echo double-click this file again.
exit /b 1

rem Runs winget install for package %1 with any extra arguments after it.
:winget
echo.
echo Installing %~1...
winget install --exact --id %* --accept-package-agreements --accept-source-agreements
exit /b 0

:need_git
call :find git.exe "%ProgramFiles%\Git\cmd" "%LOCALAPPDATA%\Programs\Git\cmd"
if defined found exit /b 0
call :winget Git.Git
call :find git.exe "%ProgramFiles%\Git\cmd" "%LOCALAPPDATA%\Programs\Git\cmd"
if defined found exit /b 0
echo Git did not install. Install it from https://git-scm.com/download/win
exit /b 1

rem Rust links with the Visual Studio C++ build tools (MSVC).
:need_msvc
call :find_msvc
if defined found exit /b 0
call :winget Microsoft.VisualStudio.2022.BuildTools --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
call :find_msvc
if defined found exit /b 0
echo The Visual Studio C++ build tools did not install. Open Visual Studio
echo Installer and add the "Desktop development with C++" workload.
exit /b 1

:find_msvc
set "found="
set "vswhere=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe"
if not exist "%vswhere%" exit /b 0
for /f "usebackq delims=" %%i in (`"%vswhere%" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath`) do set "found=1"
exit /b 0

:need_rust
call :find cargo.exe "%USERPROFILE%\.cargo\bin"
if defined found goto :rust_toolchain
call :winget Rustlang.Rustup
call :find cargo.exe "%USERPROFILE%\.cargo\bin"
if defined found goto :rust_toolchain
echo Rust did not install. Install it from https://rustup.rs
exit /b 1
:rust_toolchain
cargo --version >nul 2>&1
if not errorlevel 1 exit /b 0
rustup default stable
cargo --version >nul 2>&1
if not errorlevel 1 exit /b 0
echo Rust is installed but cargo cannot run. Run "rustup default stable".
exit /b 1

rem The build needs GStreamer's development files, which the installer adds
rem with /TYPE=devel. Saves PKG_CONFIG_PATH so later updates build too.
:need_gstreamer_dev
call :use_gstreamer
if defined gst if exist "%gst%\lib\pkgconfig\gstreamer-1.0.pc" goto :gstreamer_dev_ready
call :winget gstreamerproject.gstreamer --scope user --force --custom "/TYPE=devel"
call :use_gstreamer
if defined gst if exist "%gst%\lib\pkgconfig\gstreamer-1.0.pc" goto :gstreamer_dev_ready
echo GStreamer's development files did not install. Download the 64-bit MSVC
echo installer from https://gstreamer.freedesktop.org/download/ and choose
echo "Runtime and development headers", then double-click this file again.
exit /b 1
:gstreamer_dev_ready
set "PKG_CONFIG_PATH=%gst%\lib\pkgconfig"
setx PKG_CONFIG_PATH "%gst%\lib\pkgconfig" >nul
exit /b 0

:need_pkg_config
call :find pkg-config.exe "%gst%\bin" "%LOCALAPPDATA%\Microsoft\WinGet\Links"
if defined found exit /b 0
call :winget bloodrock.pkg-config-lite
call :find pkg-config.exe "%LOCALAPPDATA%\Microsoft\WinGet\Links"
if defined found exit /b 0
echo pkg-config did not install. Run "winget install bloodrock.pkg-config-lite".
exit /b 1

rem Uses the git clone this file is in, or clones Computer Link into
rem %USERPROFILE%\computer-link (updating it when it is already there).
:get_source
set "src=%~dp0"
set "src=%src:~0,-1%"
if exist "%src%\Cargo.toml" if exist "%src%\.git" exit /b 0
set "src=%USERPROFILE%\computer-link"
if exist "%src%\.git" goto :update_source
if exist "%src%" goto :source_taken
echo.
echo Getting the source from %repo_url%
git clone "%repo_url%" "%src%"
if errorlevel 1 goto :clone_failed
exit /b 0
:update_source
echo.
echo Updating the source in %src%
git -C "%src%" pull --ff-only
exit /b 0
:source_taken
echo %src% already exists and isn't a git clone. Move it, then try again.
exit /b 1
:clone_failed
echo Could not get the source from GitHub. Check your internet connection.
exit /b 1

rem Puts program %1 on this window's Path from the first folder after it
rem that holds it, unless it is already there. Sets found when it finds it.
:find
set "found="
set "want=%~1"
where "%want%" >nul 2>&1
if not errorlevel 1 set "found=1"
if defined found exit /b 0
:find_dir
shift
if "%~1"=="" exit /b 0
if not exist "%~1\%want%" goto :find_dir
set "PATH=%~1;%PATH%"
set "found=1"
exit /b 0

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
