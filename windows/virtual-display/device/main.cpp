/*++
Holds a software device that loads ComputerLinkIdd (IddCx).
Keep this process running while virtual displays should exist.
Hardware IDs must match ComputerLinkIdd.inf.
--*/

#include <windows.h>
#include <swdevice.h>
#include <stdio.h>

static HANDLE g_Exit = nullptr;

static BOOL WINAPI ConsoleCtrl(DWORD)
{
    if (g_Exit)
    {
        SetEvent(g_Exit);
    }
    return TRUE;
}

static VOID WINAPI CreationCallback(
    _In_ HSWDEVICE /*hSwDevice*/,
    _In_ HRESULT hrCreateResult,
    _In_opt_ PVOID pContext,
    _In_opt_ PCWSTR /*pszDeviceInstanceId*/)
{
    HANDLE hEvent = *static_cast<HANDLE*>(pContext);
    if (FAILED(hrCreateResult))
    {
        wprintf(L"SwDeviceCreate callback failed: 0x%08lx\n", hrCreateResult);
    }
    SetEvent(hEvent);
}

int wmain(int /*argc*/, wchar_t* /*argv*/[])
{
    g_Exit = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    HANDLE created = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    if (!g_Exit || !created)
    {
        return 1;
    }
    SetConsoleCtrlHandler(ConsoleCtrl, TRUE);

    HSWDEVICE hSwDevice = nullptr;
    SW_DEVICE_CREATE_INFO createInfo = {};
    PCWSTR description = L"Computer Link Virtual Display";
    PCWSTR instanceId = L"ComputerLink_Idd";
    PCWSTR hardwareIds = L"ComputerLink_Idd\0\0";
    PCWSTR compatibleIds = L"ComputerLink_Idd\0\0";

    createInfo.cbSize = sizeof(createInfo);
    createInfo.pszzCompatibleIds = compatibleIds;
    createInfo.pszInstanceId = instanceId;
    createInfo.pszzHardwareIds = hardwareIds;
    createInfo.pszDeviceDescription = description;
    createInfo.CapabilityFlags = SWDeviceCapabilitiesRemovable |
        SWDeviceCapabilitiesSilentInstall |
        SWDeviceCapabilitiesDriverRequired;

    HRESULT hr = SwDeviceCreate(
        L"ComputerLinkIdd",
        L"HTREE\\ROOT\\0",
        &createInfo,
        0,
        nullptr,
        CreationCallback,
        &created,
        &hSwDevice);
    if (hr == HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS))
    {
        // Another ComputerLinkIddDevice.exe already holds the software device.
        wprintf(L"Virtual display device already held by another process.\n");
        return 0;
    }
    if (FAILED(hr))
    {
        wprintf(L"SwDeviceCreate failed: 0x%08lx\n", hr);
        return 1;
    }

    if (WaitForSingleObject(created, 15000) != WAIT_OBJECT_0)
    {
        wprintf(L"Timed out waiting for software device creation\n");
        SwDeviceClose(hSwDevice);
        return 1;
    }

    wprintf(L"Computer Link virtual display device is running. Ctrl+C to stop.\n");
    WaitForSingleObject(g_Exit, INFINITE);
    SwDeviceClose(hSwDevice);
    return 0;
}
