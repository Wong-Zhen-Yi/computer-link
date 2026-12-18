# Computer Link Microphone

Install a virtual device only on the **host**. The viewer uses its default microphone. Linux hosts publish a temporary PipeWire source automatically, as described in [Share your microphone](../../README.md#share-your-microphone).

Choose **Computer Link Microphone** in the host recording app and keep desktop sound on your usual speakers or headphones. Other applications with microphone access can also record this input.

## macOS

From the repository root on a Mac with Xcode Command Line Tools, run

```sh
bash drivers/microphone/macos/setup.sh install
```

Restart the Mac. Choose **Computer Link Microphone** directly in the recording app. The plug-in opts out of being the system default. If you use a loopback device for desktop capture, keep it separate.

The script builds for Intel and Apple Silicon from the vendored [libASPL v3.1.2](https://github.com/gavv/libASPL/tree/47f688ed6bb637ab8b7f4b36864734b2b1f69b6b) sources in `macos/libASPL`. It copies the MIT and Apple license files into the bundle and needs no network fetch. It uses an ad hoc signature for local builds. Set `CODESIGN_ID` to use a signing identity. Run with `build` instead of `install` to create `target/microphone/ComputerLinkMic.driver` without installing it. Installation requires administrator access to copy the bundle into `/Library/Audio/Plug-Ins/HAL`.

The vendored directory includes the upstream `include`, `src` and `scripts` trees, authors list and license files. Generated C++ is checked in with the JSON definitions and upstream generators. The normal build compiles those sources directly.

To uninstall, run `bash drivers/microphone/macos/setup.sh remove` and restart the Mac.

## Windows

Computer Link creates a temporary USB microphone in user space. It uses the signed [usbip-win2 client](https://github.com/vadimgrn/usbip-win2/tree/v.0.9.8.1) and [Windows' built-in USB Audio 2 driver](https://learn.microsoft.com/windows-hardware/drivers/audio/usb-2-0-audio-drivers). No VB-CABLE, WDK, custom signing or changes to Secure Boot are required. This path is experimental until tested on a Windows host.

1. On Windows 10 x64 version 1903 or newer, Windows 11 x64 or Windows 11 ARM64, finish USB file transfers and calls first. The [installer restarts USB hubs](https://github.com/vadimgrn/usbip-win2/tree/v.0.9.8.1#install-usbip). Its publisher recommends creating a restore point.
2. Download the matching [usbip-win2 0.9.8.1 installer](https://github.com/vadimgrn/usbip-win2/releases/tag/v.0.9.8.1) and install the **Client** component in the default location. Alternatively, run the command below from the repository root in PowerShell. The script picks the architecture, verifies the SHA-256 checksum and opens the installer. Approve the installer as an administrator. For a custom location, set `USBIP_EXE` to the absolute path of `usbip.exe` before starting the host.
3. Click **Share mic** on the viewer. The first attachment may take several seconds. After **MIC ON** appears, choose **Computer Link Microphone** in your recording app. Reopen its input list if it was already open.
4. Click **Stop mic** to remove the temporary microphone. The shared USB/IP client stays installed. You can uninstall it through Windows Settings if no other apps use it.

```powershell
.\drivers\microphone\windows\setup.ps1
```

Run `cl config --check` to check client discovery. If the client is installed and attachment fails, Computer Link reports an error so you can retry. Without the client it can use an existing **Line 1 (Virtual Audio Cable)** or **CABLE Output** instead. Keep those endpoints' default names.

## Verification

Run `cargo test --lib ::usb` on any platform to exercise a simulated USB recording client, including device discovery, cancellation and Opus playback. On a Windows host with the USB/IP client, run `cargo test --lib usb_controller_reaches_xinput -- --ignored` to check enumeration and rumble. Test the macOS audio buffer with a C++17 compiler.

```sh
c++ -std=c++17 drivers/microphone/test.cpp -o target/mic-test
target/mic-test
```

On a host with the device installed, run `cargo test --lib virtual_microphone -- --ignored` to send a test tone through the virtual device and check that a recording client receives it.

For a manual check, open a recording app and select the virtual input. Start a native desktop session, press **Ctrl+Alt+I** and check that speech reaches the recorder. Mute the viewer's desktop sound and verify that speech continues. Stop sharing and check for silence. Reconnect and confirm that sharing stays off.
