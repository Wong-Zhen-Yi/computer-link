/*++
Computer Link named-pipe control for the IddCx virtual display driver.
Pipe: \\.\pipe\ComputerLinkVdd
Protocol (UTF-8 lines):
  SETCOUNT <0..4>
  SETMODE <index> <width> <height> <hz>
  SETGPU <adapter name or empty>
  PING
Replies: OK / ERR <message>
--*/

#pragma once

#include <windows.h>

namespace ComputerLink::Vdd
{
    constexpr wchar_t kPipeName[] = L"\\\\.\\pipe\\ComputerLinkVdd";
    constexpr UINT kMaxMonitors = 4;

    struct MonitorMode
    {
        UINT Width = 1920;
        UINT Height = 1080;
        UINT Hz = 60;
    };

    struct ControlState
    {
        UINT Count = 0;
        MonitorMode Modes[kMaxMonitors]{};
        wchar_t GpuName[128]{};
    };

    // Opaque device context; implemented in Driver.cpp
    class DeviceController
    {
    public:
        virtual ~DeviceController() = default;
        // Returns true only when the requested count is active (adapter ready
        // and IddCxMonitorArrival succeeded for each added monitor).
        virtual bool ApplyMonitorCount(UINT count) = 0;
        virtual void ApplyMonitorMode(UINT index, UINT width, UINT height, UINT hz) = 0;
        virtual void ApplyGpuName(const wchar_t* name) = 0;
    };

    void StartControlPipe(DeviceController* controller);
    void StopControlPipe();
    ControlState SnapshotState();
}
