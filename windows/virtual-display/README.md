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

Optional: test-sign the driver package and enable testsigning on the host (`bcdedit /set testsigning on`) until attestation signing is available.

## Install

Elevated:

```
cl monitors virtual install
```

That stages the INF via `pnputil`, starts `ComputerLinkIddDevice.exe` (Run key), and leaves the named pipe ready for Add/Remove.

## Control protocol

UTF-8 message-mode lines on `\\.\pipe\ComputerLinkVdd`:

```
SETCOUNT 2
SETMODE 0 2560 1440 144
SETGPU NVIDIA GeForce RTX 3080
PING
```

Replies: `OK` or `ERR …`.

## Provenance

Driver core derived from [Microsoft IndirectDisplay sample](https://github.com/microsoft/Windows-driver-samples/tree/main/video/IndirectDisplay) (MS-PL). See `THIRD_PARTY_NOTICES.md`.
