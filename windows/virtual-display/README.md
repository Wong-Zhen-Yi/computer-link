# Computer Link virtual display (Windows)

Owned IddCx UMDF driver that replaces MikeTheTech / Parsec VDD for Computer Link.

| Piece | Role |
|---|---|
| `driver/` | `ComputerLinkIdd.dll` — up to 4 GPU-backed monitors |
| `device/` | `ComputerLinkIddDevice.exe` — holds the software device node |
| Pipe | `\\.\pipe\ComputerLinkVdd` — `SETCOUNT` / `SETMODE` / `SETGPU` / `PING` |

Hardware ID: `Root\ComputerLink_Idd` / `ComputerLink_Idd`. Friendly name: **Computer Link Virtual Display**.

## Build (Windows + VS 2022 + WDK)

1. Install Visual Studio 2022 with **Desktop development with C++** and the **Windows Driver Kit**.
2. Open `driver/ComputerLinkIdd.vcxproj`, build **Release \| x64**.
3. Open `device/ComputerLinkIddDevice.vcxproj`, build **Release \| x64**.
4. Copy into a package folder Computer Link can find (see Install):

```
ComputerLinkIdd.dll
ComputerLinkIdd.inf
ComputerLinkIddDevice.exe
```

INF must use a numeric `UmdfLibraryVersion` (e.g. `2.25.0`) and `UmdfExtensions=IddCx0102` (the OS WUDF class name). Build with `iddcx\1.4` headers and matching `IDDCX_VERSION_*` macros.

## Install

From Choose Monitor on a Windows host: **Add virtual display**. Computer Link stages the package, asks Windows for administrator permission once if the device is missing, starts the holder, and extends the desktop. There is no Install driver button.

That flow:

1. Stages a prebuilt or locally built package under `%ProgramData%\Computer Link\vdd` (Choose Monitor never winget-installs the WDK)
2. If `ComputerLinkIdd.cat` is already in that folder, installs it as-is. Otherwise creates a non-exportable local code-signing cert (trusted in LocalMachine Root + TrustedPublisher), runs Inf2Cat, and signs the catalog/DLL — no `bcdedit testsigning`
3. Installs via `pnputil /add-driver … /install`
4. Starts one `ComputerLinkIddDevice.exe` from the interactive user session (HKCU Run key) and sends the saved `SETCOUNT`. The host does this again on startup.

The control pipe DACL allows Interactive Users read/write and SYSTEM full control (no Everyone).

Auto-extend after Add keeps CCD mode entries for already-active physical monitors (resolution and refresh rate) so the user's FPS settings are not reset; only new virtual paths get Windows-chosen modes.

## Control protocol

UTF-8 byte-mode lines on `\\.\pipe\ComputerLinkVdd`:

```
SETCOUNT 2
SETMODE 0 2560 1440 144
SETGPU NVIDIA GeForce RTX 3080
PING
```

Replies: `OK` or `ERR …`.

## Provenance

Driver core derived from [Microsoft IndirectDisplay sample](https://github.com/microsoft/Windows-driver-samples/tree/main/video/IndirectDisplay) (MS-PL). See `THIRD_PARTY_NOTICES.md`.
