/* A Windows-side controller diagnostic for comparing Wine/Proton hotplug paths. */
#define COBJMACROS
#define DIRECTINPUT_VERSION 0x0800
#include <windows.h>
#include <dbt.h>
#include <dinput.h>
#include <hidsdi.h>
#include <hidpi.h>
#include <xinput.h>

#include <stddef.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

static FILE *log_file;
static ULONGLONG started;
static HDEVNOTIFY hid_notification;
static IDirectInput8A *direct_input;
static BOOL read_raw;
static unsigned raw_messages;
static char raw_axes[256];
static wchar_t log_path[MAX_PATH];

static void log_event(const char *format, ...)
{
    va_list args;
    fprintf(log_file, "%8llu ms ", GetTickCount64() - started);
    va_start(args, format);
    vfprintf(log_file, format, args);
    va_end(args);
    fputc('\n', log_file);
    fflush(log_file);
}

static void append(char *buffer, size_t capacity, const char *format, ...)
{
    size_t used = strlen(buffer);
    va_list args;
    va_start(args, format);
    vsnprintf(buffer + used, capacity - used, format, args);
    va_end(args);
}

static void raw_devices(char *snapshot, size_t capacity)
{
    UINT count = 0;
    if (GetRawInputDeviceList(NULL, &count, sizeof(RAWINPUTDEVICELIST)) == (UINT)-1 || !count)
        return;

    RAWINPUTDEVICELIST *list = calloc(count, sizeof(*list));
    if (!list)
        return;
    if (GetRawInputDeviceList(list, &count, sizeof(*list)) == (UINT)-1) {
        free(list);
        return;
    }

    for (UINT i = 0; i < count; ++i) {
        RID_DEVICE_INFO info = { .cbSize = sizeof(info) };
        UINT size = sizeof(info);
        if (list[i].dwType != RIM_TYPEHID ||
            GetRawInputDeviceInfoA(list[i].hDevice, RIDI_DEVICEINFO, &info, &size) == (UINT)-1)
            continue;
        if (info.hid.usUsagePage != 1 || (info.hid.usUsage != 4 && info.hid.usUsage != 5))
            continue;

        append(snapshot, capacity, " raw=%04lx:%04lx/%04x:%04x",
               info.hid.dwVendorId, info.hid.dwProductId, info.hid.usUsagePage, info.hid.usUsage);
    }
    free(list);
}

static BOOL CALLBACK direct_device(const DIDEVICEINSTANCEA *instance, void *data)
{
    IDirectInputDevice8A *device = NULL;
    DIPROPDWORD vid_pid = { .diph = {
        .dwSize = sizeof(vid_pid), .dwHeaderSize = sizeof(vid_pid.diph), .dwHow = DIPH_DEVICE,
    }};
    if (SUCCEEDED(IDirectInput8_CreateDevice(direct_input, &instance->guidInstance, &device, NULL))) {
        HRESULT result = IDirectInputDevice8_GetProperty(device, DIPROP_VIDPID, &vid_pid.diph);
        if (SUCCEEDED(result))
            append(data, 4096, " dinput=%04x:%04x", LOWORD(vid_pid.dwData), HIWORD(vid_pid.dwData));
        else
            append(data, 4096, " dinput=unknown(0x%08lx)", (unsigned long)result);
        IDirectInputDevice8_Release(device);
    }
    return DIENUM_CONTINUE;
}

static void sample(void)
{
    static char last[4096] = "initial";
    static char last_axes[sizeof(raw_axes)];
    char snapshot[sizeof(last)] = "";
    raw_devices(snapshot, sizeof(snapshot));
    if (direct_input)
        IDirectInput8_EnumDevices(direct_input, DI8DEVCLASS_GAMECTRL, direct_device, snapshot, DIEDFL_ATTACHEDONLY);
    for (DWORD i = 0; i < XUSER_MAX_COUNT; ++i) {
        XINPUT_CAPABILITIES capabilities;
        if (XInputGetCapabilities(i, 0, &capabilities) == ERROR_SUCCESS)
            append(snapshot, sizeof(snapshot), " xinput=%lu/%u", i, capabilities.SubType);
    }
    if (strcmp(snapshot, last)) {
        log_event("devices%s", snapshot[0] ? snapshot : " (none)");
        strcpy(last, snapshot);
    }
    if (raw_messages) {
        log_event("HID input reports since previous sample: %u", raw_messages);
        raw_messages = 0;
    }
    if (strcmp(last_axes, raw_axes)) {
        if (raw_axes[0])
            log_event("%s", raw_axes);
        strcpy(last_axes, raw_axes);
    }
}

static void record_raw_axes(const RAWINPUT *packet, UINT size)
{
    static const char *names[] = {"X", "Y", "Z", "Rx", "Ry", "Rz"};
    const size_t offset = offsetof(RAWINPUT, data.hid.bRawData);
    if (size < offset || packet->header.dwType != RIM_TYPEHID)
        return;
    const RAWHID *hid = &packet->data.hid;
    if (!hid->dwSizeHid || !hid->dwCount || hid->dwCount > (size - offset) / hid->dwSizeHid)
        return;
    raw_messages += hid->dwCount;

    RID_DEVICE_INFO info = { .cbSize = sizeof(info) };
    UINT info_size = sizeof(info);
    HANDLE device = packet->header.hDevice;
    if (GetRawInputDeviceInfoA(device, RIDI_DEVICEINFO, &info, &info_size) == (UINT)-1 ||
        info.hid.usUsagePage != 1 || (info.hid.usUsage != 4 && info.hid.usUsage != 5))
        return;

    UINT preparsed_size = 0;
    if (GetRawInputDeviceInfoA(device, RIDI_PREPARSEDDATA, NULL, &preparsed_size) == (UINT)-1 || !preparsed_size)
        return;
    PHIDP_PREPARSED_DATA preparsed = malloc(preparsed_size);
    if (!preparsed)
        return;
    if (GetRawInputDeviceInfoA(device, RIDI_PREPARSEDDATA, preparsed, &preparsed_size) != (UINT)-1) {
        PCHAR report = (PCHAR)hid->bRawData + (size_t)(hid->dwCount - 1) * hid->dwSizeHid;
        snprintf(raw_axes, sizeof(raw_axes), "HID axes %04lx:%04lx report=%02x bytes=%lu",
                 info.hid.dwVendorId, info.hid.dwProductId, (unsigned char)report[0], hid->dwSizeHid);
        for (USAGE i = 0; i < ARRAYSIZE(names); ++i) {
            ULONG value;
            if (HidP_GetUsageValue(HidP_Input, 1, 0, (USAGE)(0x30 + i), &value, preparsed,
                                   report, hid->dwSizeHid) == HIDP_STATUS_SUCCESS)
                append(raw_axes, sizeof(raw_axes), " %s=%ld", names[i], (LONG)value);
        }
    }
    free(preparsed);
}

static LRESULT CALLBACK window_proc(HWND window, UINT message, WPARAM wparam, LPARAM lparam)
{
    switch (message) {
    case WM_TIMER:
        sample();
        return 0;
    case WM_INPUT_DEVICE_CHANGE:
        log_event("WM_INPUT_DEVICE_CHANGE %s", wparam == GIDC_ARRIVAL ? "arrival" : "removal");
        raw_axes[0] = '\0';
        return 0;
    case WM_DEVICECHANGE:
        if (wparam == DBT_DEVICEARRIVAL || wparam == DBT_DEVICEREMOVECOMPLETE)
            log_event("WM_DEVICECHANGE %s", wparam == DBT_DEVICEARRIVAL ? "arrival" : "removal");
        return 0;
    case WM_INPUT:
        if (read_raw) {
            RAWINPUT packet;
            UINT size = sizeof(packet);
            if (GetRawInputData((HRAWINPUT)lparam, RID_HEADER, &packet.header, &size,
                                sizeof(packet.header)) != (UINT)-1 && packet.header.dwType == RIM_TYPEHID) {
                if (GetRawInputData((HRAWINPUT)lparam, RID_INPUT, NULL, &size, sizeof(packet.header)) == 0) {
                    void *data = malloc(size);
                    if (data) {
                        UINT received = GetRawInputData((HRAWINPUT)lparam, RID_INPUT, data, &size, sizeof(packet.header));
                        if (received != (UINT)-1)
                            record_raw_axes(data, received);
                        free(data);
                    }
                }
            }
        }
        break;
    case WM_PAINT: {
        PAINTSTRUCT paint;
        RECT rect;
        HDC dc = BeginPaint(window, &paint);
        GetClientRect(window, &rect);
        InflateRect(&rect, -16, -16);
        DrawTextA(dc,
            "READY\n\nConnect or disconnect the DUALSHOCK 4 on the streaming client.\n"
            "Move a stick or press a button, then close this window.\n\n"
            "Results: controller-hotplug.log next to the executable.",
            -1, &rect, DT_LEFT | DT_WORDBREAK);
        EndPaint(window, &paint);
        return 0;
    }
    case WM_KEYDOWN:
        if (wparam == VK_ESCAPE) {
            DestroyWindow(window);
            return 0;
        }
        break;
    case WM_DESTROY:
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcA(window, message, wparam, lparam);
}

int WINAPI WinMain(HINSTANCE instance, HINSTANCE previous, LPSTR arguments, int show)
{
    (void)previous;
    read_raw = strcmp(arguments, "--read-raw") == 0;
    static const wchar_t log_name[] = L"controller-hotplug.log";
    DWORD length = GetModuleFileNameW(NULL, log_path, ARRAYSIZE(log_path));
    wchar_t *filename = wcsrchr(log_path, L'\\');
    if (!length || length >= ARRAYSIZE(log_path) || !filename ||
        (size_t)(filename + 1 - log_path) + ARRAYSIZE(log_name) > ARRAYSIZE(log_path))
        return 1;
    wcscpy(filename + 1, log_name);
    log_file = _wfopen(log_path, L"w");
    if (!log_file) {
        MessageBoxA(NULL, "Could not open controller-hotplug.log next to the executable.",
                    "Controller hotplug", MB_OK | MB_ICONERROR);
        return 1;
    }

    SYSTEMTIME now;
    GetLocalTime(&now);
    started = GetTickCount64();
    log_event("Started %04u-%02u-%02u %02u:%02u:%02u, read_raw=%d",
              now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond, read_raw);
    WNDCLASSA window_class = {
        .lpfnWndProc = window_proc, .hInstance = instance,
        .hbrBackground = (HBRUSH)(COLOR_WINDOW + 1), .lpszClassName = "ControllerHotplug",
    };
    if (!RegisterClassA(&window_class))
        return 1;
    HWND window = CreateWindowExA(0, window_class.lpszClassName, "Controller hotplug",
        WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 600, 260, NULL, NULL, instance, NULL);
    if (!window)
        return 1;

    RAWINPUTDEVICE devices[] = {
        {1, 4, RIDEV_DEVNOTIFY | RIDEV_INPUTSINK, window},
        {1, 5, RIDEV_DEVNOTIFY | RIDEV_INPUTSINK, window},
    };
    BOOL registered = RegisterRawInputDevices(devices, ARRAYSIZE(devices), sizeof(devices[0]));
    log_event("Raw Input registration=%d error=%lu", registered, registered ? 0 : GetLastError());
    DEV_BROADCAST_DEVICEINTERFACE_A notify = {
        .dbcc_size = sizeof(notify), .dbcc_devicetype = DBT_DEVTYP_DEVICEINTERFACE,
    };
    HidD_GetHidGuid(&notify.dbcc_classguid);
    hid_notification = RegisterDeviceNotificationA(window, &notify, DEVICE_NOTIFY_WINDOW_HANDLE);
    log_event("HID interface notification registration=%d", hid_notification != NULL);
    HRESULT result = DirectInput8Create(instance, DIRECTINPUT_VERSION, &IID_IDirectInput8A,
                                       (void **)&direct_input, NULL);
    log_event("DirectInput initialization=0x%08lx", (unsigned long)result);

    log_event("READY");
    ShowWindow(window, show);
    sample();
    SetTimer(window, 1, 250, NULL);
    MSG message;
    BOOL next;
    while ((next = GetMessageA(&message, NULL, 0, 0)) > 0) {
        TranslateMessage(&message);
        DispatchMessageA(&message);
    }
    if (hid_notification)
        UnregisterDeviceNotification(hid_notification);
    if (direct_input)
        IDirectInput8_Release(direct_input);
    log_event("Finished");
    fclose(log_file);
    return next == -1;
}
