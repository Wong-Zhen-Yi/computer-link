#include "Control.h"

#include <cstdio>
#include <cstring>

#include <mutex>
#include <string>
#include <thread>
#include <vector>

#include <sddl.h>

namespace ComputerLink::Vdd
{
    namespace
    {
        std::mutex g_Mutex;
        ControlState g_State{};
        DeviceController* g_Controller = nullptr;
        bool g_Running = false;
        HANDLE g_Thread = nullptr;

        void Reply(HANDLE pipe, const char* text)
        {
            DWORD written = 0;
            WriteFile(pipe, text, (DWORD)strlen(text), &written, nullptr);
        }

        void HandleLine(HANDLE pipe, const std::string& line)
        {
            if (line == "PING")
            {
                Reply(pipe, "OK\n");
                return;
            }

            if (line.rfind("SETCOUNT ", 0) == 0)
            {
                int count = atoi(line.c_str() + 9);
                if (count < 0 || count > (int)kMaxMonitors)
                {
                    Reply(pipe, "ERR count out of range\n");
                    return;
                }
                {
                    std::lock_guard<std::mutex> lock(g_Mutex);
                    g_State.Count = (UINT)count;
                    if (g_Controller)
                    {
                        g_Controller->ApplyMonitorCount(g_State.Count);
                    }
                }
                Reply(pipe, "OK\n");
                return;
            }

            if (line.rfind("SETMODE ", 0) == 0)
            {
                unsigned index = 0, width = 0, height = 0, hz = 0;
                if (sscanf_s(line.c_str() + 8, "%u %u %u %u", &index, &width, &height, &hz) != 4)
                {
                    Reply(pipe, "ERR bad SETMODE\n");
                    return;
                }
                if (index >= kMaxMonitors || width < 640 || height < 480 || hz < 30 || hz > 240)
                {
                    Reply(pipe, "ERR SETMODE out of range\n");
                    return;
                }
                {
                    std::lock_guard<std::mutex> lock(g_Mutex);
                    g_State.Modes[index] = { width, height, hz };
                    if (g_Controller)
                    {
                        g_Controller->ApplyMonitorMode(index, width, height, hz);
                    }
                }
                Reply(pipe, "OK\n");
                return;
            }

            if (line.rfind("SETGPU ", 0) == 0 || line == "SETGPU")
            {
                std::string name = (line.size() > 7) ? line.substr(7) : std::string();
                while (!name.empty() && (name.back() == '\r' || name.back() == '\n' || name.back() == ' '))
                {
                    name.pop_back();
                }
                {
                    std::lock_guard<std::mutex> lock(g_Mutex);
                    if (name.empty())
                    {
                        g_State.GpuName[0] = L'\0';
                    }
                    else
                    {
                        MultiByteToWideChar(
                            CP_UTF8,
                            0,
                            name.c_str(),
                            -1,
                            g_State.GpuName,
                            (int)(sizeof(g_State.GpuName) / sizeof(g_State.GpuName[0])));
                    }
                    if (g_Controller)
                    {
                        g_Controller->ApplyGpuName(g_State.GpuName);
                    }
                }
                Reply(pipe, "OK\n");
                return;
            }

            Reply(pipe, "ERR unknown command\n");
        }

        void HandleClient(HANDLE pipe)
        {
            char buffer[512];
            DWORD bytesRead = 0;
            if (!ReadFile(pipe, buffer, sizeof(buffer) - 1, &bytesRead, nullptr) || bytesRead == 0)
            {
                return;
            }
            buffer[bytesRead] = '\0';
            std::string line(buffer);
            while (!line.empty() && (line.back() == '\n' || line.back() == '\r'))
            {
                line.pop_back();
            }
            HandleLine(pipe, line);
        }

        DWORD WINAPI PipeThread(LPVOID)
        {
            SECURITY_ATTRIBUTES sa{};
            sa.nLength = sizeof(sa);
            // Local users can talk to the pipe (Computer Link host / CLI).
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                L"D:(A;;GA;;;WD)(A;;GA;;;RC)(A;;GA;;;SY)",
                SDDL_REVISION_1,
                &sa.lpSecurityDescriptor,
                nullptr);

            while (g_Running)
            {
                HANDLE pipe = CreateNamedPipeW(
                    kPipeName,
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    1024,
                    1024,
                    0,
                    &sa);
                if (pipe == INVALID_HANDLE_VALUE)
                {
                    Sleep(500);
                    continue;
                }

                BOOL connected = ConnectNamedPipe(pipe, nullptr)
                    ? TRUE
                    : (GetLastError() == ERROR_PIPE_CONNECTED);
                if (connected)
                {
                    HandleClient(pipe);
                }
                DisconnectNamedPipe(pipe);
                CloseHandle(pipe);
            }

            if (sa.lpSecurityDescriptor)
            {
                LocalFree(sa.lpSecurityDescriptor);
            }
            return 0;
        }
    }

    void StartControlPipe(DeviceController* controller)
    {
        std::lock_guard<std::mutex> lock(g_Mutex);
        g_Controller = controller;
        if (g_Running)
        {
            return;
        }
        g_Running = true;
        g_Thread = CreateThread(nullptr, 0, PipeThread, nullptr, 0, nullptr);
    }

    void StopControlPipe()
    {
        {
            std::lock_guard<std::mutex> lock(g_Mutex);
            g_Running = false;
            g_Controller = nullptr;
        }
        // Nudge the blocking ConnectNamedPipe.
        HANDLE client = CreateFileW(
            kPipeName,
            GENERIC_READ | GENERIC_WRITE,
            0,
            nullptr,
            OPEN_EXISTING,
            0,
            nullptr);
        if (client != INVALID_HANDLE_VALUE)
        {
            CloseHandle(client);
        }
        if (g_Thread)
        {
            WaitForSingleObject(g_Thread, 2000);
            CloseHandle(g_Thread);
            g_Thread = nullptr;
        }
    }

    ControlState SnapshotState()
    {
        std::lock_guard<std::mutex> lock(g_Mutex);
        return g_State;
    }
}
