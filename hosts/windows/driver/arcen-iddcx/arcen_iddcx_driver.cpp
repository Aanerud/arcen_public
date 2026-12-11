// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#include <initguid.h>

#include <windows.h>
#include <wdf.h>
#include <d3d11.h>
#include <dxgi1_2.h>
#include <iddcx/1.4/IddCx.h>

#include "arcen_iddcx_contract.h"
#include "arcen_iddcx_guids.h"
#include "arcen_iddcx_model.h"

#include <array>
#include <cstdint>
#include <cstring>
#include <new>

extern "C" DRIVER_INITIALIZE DriverEntry;
EVT_WDF_DRIVER_DEVICE_ADD ArcenIddCxDeviceAdd;
EVT_WDF_OBJECT_CONTEXT_CLEANUP ArcenIddCxDeviceCleanup;
EVT_WDF_DEVICE_D0_ENTRY ArcenIddCxDeviceD0Entry;
EVT_WDF_DEVICE_D0_EXIT ArcenIddCxDeviceD0Exit;
EVT_WDF_FILE_CLEANUP ArcenIddCxFileCleanup;

EVT_IDD_CX_DEVICE_IO_CONTROL ArcenIddCxDeviceIoControl;
EVT_IDD_CX_PARSE_MONITOR_DESCRIPTION ArcenIddCxParseMonitorDescription;
EVT_IDD_CX_ADAPTER_INIT_FINISHED ArcenIddCxAdapterInitFinished;
EVT_IDD_CX_ADAPTER_COMMIT_MODES ArcenIddCxAdapterCommitModes;
EVT_IDD_CX_MONITOR_GET_DEFAULT_DESCRIPTION_MODES
    ArcenIddCxMonitorGetDefaultDescriptionModes;
EVT_IDD_CX_MONITOR_QUERY_TARGET_MODES ArcenIddCxMonitorQueryTargetModes;
EVT_IDD_CX_MONITOR_ASSIGN_SWAPCHAIN ArcenIddCxMonitorAssignSwapChain;
EVT_IDD_CX_MONITOR_UNASSIGN_SWAPCHAIN ArcenIddCxMonitorUnassignSwapChain;
EVT_WDF_WORKITEM ArcenIddCxRetireMonitors;

namespace {

constexpr wchar_t EndpointModel[] = L"Arcen Dynamic Virtual Display";
constexpr wchar_t EndpointManufacturer[] = L"Arcen";
constexpr DWORD SwapChainStartTimeoutMs = 5000;
constexpr DWORD SwapChainStopTimeoutMs = 5000;

#ifndef STATUS_GRAPHICS_INDIRECT_DISPLAY_ABANDON_SWAPCHAIN
#define STATUS_GRAPHICS_INDIRECT_DISPLAY_ABANDON_SWAPCHAIN \
    ((NTSTATUS)0xC01E0012L)
#endif

[[nodiscard]] bool LuidEquals(const LUID& left,
                              const ARCEN_IDDCX_ADAPTER_LUID& right) noexcept {
    return left.LowPart == right.LowPart &&
           left.HighPart == right.HighPart;
}

[[nodiscard]] ARCEN_IDDCX_ADAPTER_LUID ToContractLuid(
    const LUID& luid) noexcept {
    return {luid.LowPart, luid.HighPart};
}

[[nodiscard]] LUID ToWindowsLuid(
    const ARCEN_IDDCX_ADAPTER_LUID& luid) noexcept {
    LUID value{};
    value.LowPart = luid.LowPart;
    value.HighPart = luid.HighPart;
    return value;
}

[[nodiscard]] DISPLAYCONFIG_ROTATION ToRotation(
    const uint32_t degrees) noexcept {
    switch (degrees) {
        case 90:
            return DISPLAYCONFIG_ROTATION_ROTATE90;
        case 180:
            return DISPLAYCONFIG_ROTATION_ROTATE180;
        case 270:
            return DISPLAYCONFIG_ROTATION_ROTATE270;
        default:
            return DISPLAYCONFIG_ROTATION_IDENTITY;
    }
}

[[nodiscard]] DISPLAYCONFIG_VIDEO_SIGNAL_INFO BuildSignalInfo(
    const ARCEN_IDDCX_MODE& mode,
    const UINT vsyncDivider) noexcept {
    const UINT horizontalBlank =
        ((mode.Width / 5u < 160u ? 160u : mode.Width / 5u) + 7u) &
        ~7u;
    const UINT verticalBlank = 45u;
    const UINT horizontalTotal = mode.Width + horizontalBlank;
    const UINT verticalTotal = mode.Height + verticalBlank;
    const UINT64 pixelRate =
        static_cast<UINT64>(horizontalTotal) *
        static_cast<UINT64>(verticalTotal) *
        static_cast<UINT64>(mode.RefreshMillihz) / 1000u;

    DISPLAYCONFIG_VIDEO_SIGNAL_INFO signal{};
    signal.pixelRate = pixelRate;
    signal.hSyncFreq.Numerator =
        static_cast<UINT32>(pixelRate > UINT32_MAX ? UINT32_MAX
                                                   : pixelRate);
    signal.hSyncFreq.Denominator = horizontalTotal;
    signal.vSyncFreq.Numerator = mode.RefreshMillihz;
    signal.vSyncFreq.Denominator = 1000u;
    signal.activeSize.cx = mode.Width;
    signal.activeSize.cy = mode.Height;
    signal.totalSize.cx = horizontalTotal;
    signal.totalSize.cy = verticalTotal;
    signal.videoStandard = 255;
    signal.scanLineOrdering =
        DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
    signal.AdditionalSignalInfo.vSyncFreqDivider = vsyncDivider;
    return signal;
}

// Every swapchain the driver accepts is owned by one pump worker. The worker
// is reference-counted so an owner can retire it without waiting: the owner
// signals stop and drops its reference, and the worker deletes the swapchain
// and frees the pump when it actually leaves, however long a stalled graphics
// driver keeps it in device creation.
class SwapChainPump final {
public:
    enum class StartOutcome {
        // No worker exists and the swapchain was never touched.
        NotStarted,
        // The worker set its device and is draining frames.
        Running,
        // The worker exists, failed or has not reported in time; it owns the
        // swapchain and deletes it when it leaves.
        Retiring,
    };

    SwapChainPump(const IDDCX_SWAPCHAIN swapChain,
                  const HANDLE surfaceAvailable,
                  const LUID renderAdapter) noexcept
        : swapChain_(swapChain),
          surfaceAvailable_(surfaceAvailable),
          renderAdapter_(renderAdapter),
          stopEvent_(nullptr),
          readyEvent_(nullptr),
          thread_(nullptr),
          startStatus_(E_FAIL),
          references_(1) {}

    SwapChainPump(const SwapChainPump&) = delete;
    SwapChainPump& operator=(const SwapChainPump&) = delete;

    [[nodiscard]] StartOutcome Start(NTSTATUS* status) noexcept {
        stopEvent_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        readyEvent_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (stopEvent_ == nullptr || readyEvent_ == nullptr) {
            *status = STATUS_INSUFFICIENT_RESOURCES;
            return StartOutcome::NotStarted;
        }
        InterlockedIncrement(&references_);
        thread_ = CreateThread(nullptr, 0, ThreadEntry, this, 0, nullptr);
        if (thread_ == nullptr) {
            InterlockedDecrement(&references_);
            *status = STATUS_INSUFFICIENT_RESOURCES;
            return StartOutcome::NotStarted;
        }
        const DWORD wait =
            WaitForSingleObject(readyEvent_, SwapChainStartTimeoutMs);
        if (wait != WAIT_OBJECT_0) {
            *status = STATUS_IO_TIMEOUT;
            return StartOutcome::Retiring;
        }
        if (FAILED(startStatus_)) {
            *status = static_cast<NTSTATUS>(startStatus_);
            return StartOutcome::Retiring;
        }
        *status = STATUS_SUCCESS;
        return StartOutcome::Running;
    }

    // Signals the worker to stop and drops the owner's reference. Waits at
    // most `waitMs` for the worker to leave; zero never waits, so a caller
    // holding the device lock can retire a pump.
    void Retire(const DWORD waitMs) noexcept {
        if (stopEvent_ != nullptr) {
            SetEvent(stopEvent_);
        }
        if (waitMs != 0 && thread_ != nullptr) {
            (void)WaitForSingleObject(thread_, waitMs);
        }
        Release();
    }

private:
    ~SwapChainPump() {
        if (thread_ != nullptr) {
            CloseHandle(thread_);
        }
        if (readyEvent_ != nullptr) {
            CloseHandle(readyEvent_);
        }
        if (stopEvent_ != nullptr) {
            CloseHandle(stopEvent_);
        }
    }

    void Release() noexcept {
        if (InterlockedDecrement(&references_) == 0) {
            delete this;
        }
    }

    static DWORD WINAPI ThreadEntry(void* context) noexcept {
        auto* pump = static_cast<SwapChainPump*>(context);
        pump->Run();
        pump->Release();
        return 0;
    }

    void Run() noexcept {
        IDXGIFactory1* factory = nullptr;
        IDXGIAdapter1* adapter = nullptr;
        ID3D11Device* device = nullptr;
        ID3D11DeviceContext* deviceContext = nullptr;
        IDXGIDevice* dxgiDevice = nullptr;

        HRESULT status =
            CreateDXGIFactory1(IID_PPV_ARGS(&factory));
        if (SUCCEEDED(status) && factory == nullptr) {
            status = E_POINTER;
        }
        if (SUCCEEDED(status)) {
            for (UINT index = 0;; ++index) {
                IDXGIAdapter1* candidate = nullptr;
                const HRESULT enumeration =
                    factory->EnumAdapters1(index, &candidate);
                if (enumeration == DXGI_ERROR_NOT_FOUND) {
                    break;
                }
                if (FAILED(enumeration) || candidate == nullptr) {
                    if (candidate != nullptr) {
                        candidate->Release();
                    }
                    status = FAILED(enumeration) ? enumeration
                                                 : E_POINTER;
                    break;
                }
                DXGI_ADAPTER_DESC1 description{};
                const HRESULT descriptionStatus =
                    candidate->GetDesc1(&description);
                if (SUCCEEDED(descriptionStatus) &&
                    description.AdapterLuid.LowPart ==
                        renderAdapter_.LowPart &&
                    description.AdapterLuid.HighPart ==
                        renderAdapter_.HighPart) {
                    adapter = candidate;
                    break;
                }
                candidate->Release();
            }
            if (SUCCEEDED(status) && adapter == nullptr) {
                status = DXGI_ERROR_NOT_FOUND;
            }
        }
        if (SUCCEEDED(status)) {
            D3D_FEATURE_LEVEL featureLevel{};
            status = D3D11CreateDevice(
                adapter, D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0,
                D3D11_SDK_VERSION, &device, &featureLevel,
                &deviceContext);
            if (SUCCEEDED(status) && device == nullptr) {
                status = E_POINTER;
            }
        }
        if (SUCCEEDED(status)) {
            status = device->QueryInterface(IID_PPV_ARGS(&dxgiDevice));
            if (SUCCEEDED(status) && dxgiDevice == nullptr) {
                status = E_POINTER;
            }
        }
        if (SUCCEEDED(status) &&
            WaitForSingleObject(stopEvent_, 0) == WAIT_OBJECT_0) {
            status = E_ABORT;
        }
        if (SUCCEEDED(status)) {
            IDARG_IN_SWAPCHAINSETDEVICE setDevice{};
            setDevice.pDevice = dxgiDevice;
            status = IddCxSwapChainSetDevice(swapChain_, &setDevice);
        }
        startStatus_ = status;
        SetEvent(readyEvent_);

        if (SUCCEEDED(status)) {
            const HANDLE events[2] = {stopEvent_, surfaceAvailable_};
            for (;;) {
                const DWORD wait =
                    WaitForMultipleObjects(2, events, FALSE, INFINITE);
                if (wait != WAIT_OBJECT_0 + 1) {
                    break;
                }
                IDARG_OUT_RELEASEANDACQUIREBUFFER buffer{};
                const HRESULT acquire =
                    IddCxSwapChainReleaseAndAcquireBuffer(
                        swapChain_, &buffer);
                if (acquire == E_PENDING) {
                    continue;
                }
                if (FAILED(acquire)) {
                    break;
                }
                // The acquired surface carries a reference that belongs to
                // the driver; the pump only drains, so it returns it at once.
                if (buffer.MetaData.pSurface != nullptr) {
                    buffer.MetaData.pSurface->Release();
                    buffer.MetaData.pSurface = nullptr;
                }
                if (FAILED(IddCxSwapChainFinishedProcessingFrame(
                        swapChain_))) {
                    break;
                }
            }
        }

        if (dxgiDevice != nullptr) {
            dxgiDevice->Release();
        }
        if (deviceContext != nullptr) {
            deviceContext->Release();
        }
        if (device != nullptr) {
            device->Release();
        }
        if (adapter != nullptr) {
            adapter->Release();
        }
        if (factory != nullptr) {
            factory->Release();
        }
        // The swapchain is the worker's from assignment on. Deleting it
        // when processing ends is what tells the OS to assign a new one.
        WdfObjectDelete(static_cast<WDFOBJECT>(swapChain_));
    }

    IDDCX_SWAPCHAIN swapChain_;
    HANDLE surfaceAvailable_;
    LUID renderAdapter_;
    HANDLE stopEvent_;
    HANDLE readyEvent_;
    HANDLE thread_;
    HRESULT startStatus_;
    volatile LONG references_;
};

struct MonitorSlot {
    IDDCX_MONITOR MonitorObject;
    ARCEN_IDDCX_MONITOR_DESCRIPTOR Descriptor;
    ARCEN_IDDCX_MONITOR_BINDING Binding;
    SwapChainPump* Pump;
    uint32_t SwapChainFailures;
    NTSTATUS LastSwapChainFailure;
    // The monitor exhausted its swapchain attempts and waits for the retire
    // work item to depart it.
    bool RetirePending;

    MonitorSlot() noexcept
        : MonitorObject(nullptr),
          Descriptor{},
          Binding{},
          Pump(nullptr),
          SwapChainFailures(0),
          LastSwapChainFailure(STATUS_SUCCESS),
          RetirePending(false) {}
};

struct DeviceState {
    explicit DeviceState(const WDFDEVICE device) noexcept
        : Device(device),
          AdapterObject(nullptr),
          RetireWork(nullptr),
          AdapterState(ARCEN_IDDCX_ADAPTER_NOT_STARTED),
          ActiveGeneration(0),
          ActiveMonitorCount(0),
          Owner(nullptr),
          ActiveRequest{},
          HasActiveRequest(false),
          Slots{} {
        InitializeCriticalSection(&TopologyMutex);
        InitializeCriticalSection(&Lock);
    }

    ~DeviceState() {
        DeleteCriticalSection(&Lock);
        DeleteCriticalSection(&TopologyMutex);
    }

    // Serializes topology operations (apply, remove, owner cleanup, stop,
    // the retire work item) and the status reads, which must not see one
    // half-done. No IddCx callback takes it and nothing waits for the retire
    // work item while holding it, so it may be held across
    // IddCxMonitorDeparture. Taken before Lock, never while holding it
    // (TopologyLock).
    CRITICAL_SECTION TopologyMutex;
    // Guards the state below. IddCx callbacks take it, so it is never held
    // across a call that may wait on one (IddCxMonitorDeparture).
    CRITICAL_SECTION Lock;
    WDFDEVICE Device;
    IDDCX_ADAPTER AdapterObject;
    WDFWORKITEM RetireWork;
    uint32_t AdapterState;
    uint32_t ActiveGeneration;
    uint32_t ActiveMonitorCount;
    WDFFILEOBJECT Owner;
    ARCEN_IDDCX_APPLY_REQUEST ActiveRequest;
    bool HasActiveRequest;
    std::array<MonitorSlot, ARCEN_IDDCX_MAX_MONITORS> Slots;
};

struct DeviceContext {
    DeviceState* State;
};

struct MonitorContext {
    DeviceState* State;
    uint32_t ConnectorIndex;
    // Written once, after IddCxMonitorCreate and before IddCxMonitorArrival,
    // and never again: the mode callbacks answer from it without a lock.
    // It lives as long as the IDDCX_MONITOR, while the slot is reset and
    // reused by the next topology on that connector.
    ARCEN_IDDCX_MONITOR_DESCRIPTOR Descriptor;
};

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(DeviceContext,
                                   ArcenGetDeviceContext);
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(MonitorContext,
                                   ArcenGetMonitorContext);

DeviceState* volatile GlobalState = nullptr;

class DeviceLock final {
public:
    explicit DeviceLock(DeviceState* state) noexcept : state_(state) {
        EnterCriticalSection(&state_->Lock);
    }
    ~DeviceLock() {
        LeaveCriticalSection(&state_->Lock);
    }
    DeviceLock(const DeviceLock&) = delete;
    DeviceLock& operator=(const DeviceLock&) = delete;

private:
    DeviceState* state_;
};

class TopologyLock final {
public:
    explicit TopologyLock(DeviceState* state) noexcept : state_(state) {
        EnterCriticalSection(&state_->TopologyMutex);
    }
    ~TopologyLock() {
        LeaveCriticalSection(&state_->TopologyMutex);
    }
    TopologyLock(const TopologyLock&) = delete;
    TopologyLock& operator=(const TopologyLock&) = delete;

private:
    DeviceState* state_;
};

[[nodiscard]] DeviceState* StateFromDevice(
    const WDFDEVICE device) noexcept {
    const auto context = ArcenGetDeviceContext(device);
    return context == nullptr ? nullptr : context->State;
}

[[nodiscard]] MonitorSlot* SlotFromMonitor(
    const IDDCX_MONITOR monitor) noexcept {
    const auto context = ArcenGetMonitorContext(monitor);
    if (context == nullptr || context->State == nullptr ||
        context->ConnectorIndex >= ARCEN_IDDCX_MAX_MONITORS) {
        return nullptr;
    }
    return &context->State->Slots[context->ConnectorIndex];
}

void ResetSlot(MonitorSlot& slot) noexcept {
    if (slot.Pump != nullptr) {
        slot.Pump->Retire(0);
        slot.Pump = nullptr;
    }
    slot.MonitorObject = nullptr;
    slot.Descriptor = {};
    slot.Binding = {};
    slot.SwapChainFailures = 0;
    slot.LastSwapChainFailure = STATUS_SUCCESS;
    slot.RetirePending = false;
}

// What DetachAllLocked took out of the slots, departed by DepartDetached
// once the device lock is released.
struct Departures {
    std::array<IDDCX_MONITOR, ARCEN_IDDCX_MAX_MONITORS> Monitors{};
    std::array<SwapChainPump*, ARCEN_IDDCX_MAX_MONITORS> Pumps{};
};

// Empties every slot and the active topology under the device lock and
// hands back the monitors and pump workers to stop. A callback for a
// detached monitor finds its slot released and refuses or ignores it.
// A pending retire is dropped with its slot: the monitor departs here
// instead of from the retire work item. The owner stays: the caller
// releases it (arcen::iddcx::DepartThenRelease, arcen::iddcx::ReleasesOwner).
[[nodiscard]] Departures DetachAllLocked(DeviceState* state) noexcept {
    Departures departures;
    for (size_t index = 0; index < state->Slots.size(); ++index) {
        auto& slot = state->Slots[index];
        departures.Pumps[index] = slot.Pump;
        slot.Pump = nullptr;
        departures.Monitors[index] = slot.MonitorObject;
        ResetSlot(slot);
    }
    state->ActiveGeneration = 0;
    state->ActiveMonitorCount = 0;
    state->ActiveRequest = {};
    state->HasActiveRequest = false;
    return departures;
}

// Gives a monitor the OS did not depart back to its connector, failed and
// with the departure's status. Its swapchain failures read exhausted, so an
// assignment the OS still makes is abandoned and re-queues the retire work
// item, never a pump. The caller holds the topology lock from detaching the
// monitor until here, and only an apply under that lock arrives a monitor,
// so the slot is still empty.
void KeepUndepartedLocked(MonitorSlot& slot, const uint32_t connectorIndex,
                          const IDDCX_MONITOR monitor,
                          const NTSTATUS status) noexcept {
    slot.MonitorObject = monitor;
    const auto context = ArcenGetMonitorContext(monitor);
    if (context != nullptr) {
        slot.Descriptor = context->Descriptor;
    }
    slot.Binding = {};
    slot.Binding.ConnectorIndex = connectorIndex;
    slot.Binding.State = ARCEN_IDDCX_BINDING_FAILED;
    slot.SwapChainFailures = arcen::iddcx::MaxSwapChainAttempts;
    slot.LastSwapChainFailure = status;
    slot.RetirePending = false;
}

// Stops the detached pumps and departs the detached monitors: the one path
// every departure takes (replacement, rollback, remove, owner cleanup,
// adapter stop, retire). A monitor whose departure fails goes back to its
// slot (KeepUndepartedLocked), so it is departed again by the next change
// however often that fails, and the failure is returned: no caller arrives
// a monitor unless this succeeds. Called with the topology lock held and
// the device lock released: departing destroys the IDDCX_MONITOR and its
// child IDDCX_SWAPCHAIN, which the OS unassigns through
// EvtIddCxMonitorUnassignSwapChain (MS Learn "IddCx Objects", IDDCX_MONITOR
// and IDDCX_SWAPCHAIN), and IddCxMonitorDeparture documents no thread on
// which that happens. That callback takes the device lock, so holding it
// here could deadlock the departure.
[[nodiscard]] NTSTATUS DepartDetached(DeviceState* state,
                                      const Departures& departures) noexcept {
    for (auto* pump : departures.Pumps) {
        if (pump != nullptr) {
            pump->Retire(0);
        }
    }
    return arcen::iddcx::DepartDetachedMonitors(
        departures.Monitors, STATUS_SUCCESS,
        [](const IDDCX_MONITOR monitor) {
            return IddCxMonitorDeparture(monitor);
        },
        [](const NTSTATUS status) { return NT_SUCCESS(status); },
        [state](const size_t index, const IDDCX_MONITOR monitor,
                const NTSTATUS status) {
            DeviceLock lock(state);
            KeepUndepartedLocked(state->Slots[index],
                                 static_cast<uint32_t>(index), monitor,
                                 status);
        });
}

// Departs what was detached for `owner`, then releases that owner when
// arcen::iddcx::ReleasesOwner(end, ...) holds: a withdrawn topology only
// once every monitor departed, a closed handle's always. Called with the
// topology lock held and the device lock released.
[[nodiscard]] NTSTATUS DepartAndRelease(DeviceState* state,
                                        const arcen::iddcx::TopologyEnd end,
                                        const WDFFILEOBJECT owner,
                                        const Departures& departures) noexcept {
    return arcen::iddcx::DepartThenRelease<NTSTATUS>(
        end, departures,
        [state](const Departures& detached) {
            return DepartDetached(state, detached);
        },
        [](const NTSTATUS status) { return NT_SUCCESS(status); },
        [state, owner] {
            DeviceLock lock(state);
            if (state->Owner == owner) {
                state->Owner = nullptr;
            }
        });
}

// Detaches every monitor under the device lock, then departs them outside
// it and releases the owner (DepartAndRelease). The caller holds the
// topology lock. With `onlyOwner`, nothing is departed unless that file
// object owns the topology.
[[nodiscard]] NTSTATUS DepartAll(DeviceState* state,
                                 const arcen::iddcx::TopologyEnd end,
                                 const WDFFILEOBJECT onlyOwner = nullptr) noexcept {
    Departures departures;
    WDFFILEOBJECT owner = nullptr;
    {
        DeviceLock lock(state);
        if (onlyOwner != nullptr && state->Owner != onlyOwner) {
            return STATUS_SUCCESS;
        }
        owner = state->Owner;
        departures = DetachAllLocked(state);
    }
    return DepartAndRelease(state, end, owner, departures);
}

[[nodiscard]] GUID ContainerIdFor(
    const ARCEN_IDDCX_MONITOR_DESCRIPTOR& descriptor) noexcept {
    GUID container = GUID_CONTAINER_ARCEN_IDDCX_BASE;
    container.Data1 ^= descriptor.SerialNumber;
    container.Data4[7] = static_cast<unsigned char>(
        container.Data4[7] ^ descriptor.ConnectorIndex);
    return container;
}

[[nodiscard]] NTSTATUS ArriveMonitorLocked(
    DeviceState* state,
    const ARCEN_IDDCX_MONITOR_DESCRIPTOR& descriptor) noexcept {
    if (descriptor.ConnectorIndex >= state->Slots.size()) {
        return STATUS_INVALID_PARAMETER;
    }
    auto& slot = state->Slots[descriptor.ConnectorIndex];
    if (slot.MonitorObject != nullptr) {
        return STATUS_OBJECT_NAME_COLLISION;
    }

    IDDCX_MONITOR_INFO monitorInfo{};
    monitorInfo.Size = sizeof(monitorInfo);
    monitorInfo.MonitorType =
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED;
    monitorInfo.ConnectorIndex = descriptor.ConnectorIndex;
    monitorInfo.MonitorDescription.Size =
        sizeof(monitorInfo.MonitorDescription);
    monitorInfo.MonitorDescription.Type =
        IDDCX_MONITOR_DESCRIPTION_TYPE_EDID;
    monitorInfo.MonitorDescription.DataSize =
        ARCEN_IDDCX_EDID_BYTES;
    monitorInfo.MonitorDescription.pData =
        const_cast<uint8_t*>(descriptor.Edid);
    monitorInfo.MonitorContainerId =
        ContainerIdFor(descriptor);

    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes,
                                            MonitorContext);
    IDARG_IN_MONITORCREATE input{};
    input.ObjectAttributes = &attributes;
    input.pMonitorInfo = &monitorInfo;
    IDARG_OUT_MONITORCREATE output{};
    NTSTATUS status = IddCxMonitorCreate(
        state->AdapterObject, &input, &output);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    const auto context =
        ArcenGetMonitorContext(output.MonitorObject);
    context->State = state;
    context->ConnectorIndex = descriptor.ConnectorIndex;
    context->Descriptor = descriptor;
    slot.MonitorObject = output.MonitorObject;
    slot.Descriptor = descriptor;
    slot.Binding.ConnectorIndex = descriptor.ConnectorIndex;
    slot.Binding.State = ARCEN_IDDCX_BINDING_ARRIVING;

    IDARG_OUT_MONITORARRIVAL arrival{};
    status = IddCxMonitorArrival(slot.MonitorObject, &arrival);
    if (!NT_SUCCESS(status)) {
        slot.Binding.State = ARCEN_IDDCX_BINDING_FAILED;
        return status;
    }
    slot.Binding.State = ARCEN_IDDCX_BINDING_PRESENT;
    slot.Binding.OsAdapter =
        ToContractLuid(arrival.OsAdapterLuid);
    slot.Binding.OsTargetId = arrival.OsTargetId;
    return STATUS_SUCCESS;
}

[[nodiscard]] NTSTATUS ApplyDisplayConfigLocked(
    DeviceState* state,
    const ARCEN_IDDCX_APPLY_REQUEST& request) noexcept {
    std::array<IDDCX_DISPLAYCONFIGPATH,
               ARCEN_IDDCX_MAX_MONITORS>
        paths{};
    for (uint32_t index = 0; index < request.MonitorCount;
         ++index) {
        const auto& descriptor = request.Monitors[index];
        auto& path = paths[index];
        path.Size = sizeof(path);
        path.MonitorObject =
            state->Slots[descriptor.ConnectorIndex].MonitorObject;
        path.Position.x = descriptor.DesktopX;
        path.Position.y = descriptor.DesktopY;
        const auto& preferred =
            descriptor.Modes[descriptor.PreferredModeIndex];
        path.Resolution.cx = preferred.Width;
        path.Resolution.cy = preferred.Height;
        path.Rotation = ToRotation(descriptor.RotationDegrees);
        path.RefreshRate.Numerator =
            preferred.RefreshMillihz;
        path.RefreshRate.Denominator = 1000u;
        path.VSyncFreqDivider = 1u;
        path.MonitorScaleFactor = 100u;
        path.PhysicalWidthOverride =
            descriptor.PhysicalWidthMm;
        path.PhysicalHeightOverride =
            descriptor.PhysicalHeightMm;
    }
    IDARG_IN_ADAPTERDISPLAYCONFIGUPDATE update{};
    update.PathCount = request.MonitorCount;
    update.pPaths = paths.data();
    return IddCxAdapterDisplayConfigUpdate(
        state->AdapterObject, &update);
}

// Replaces the topology. Called with the topology lock held and the device
// lock released: the device lock is taken for each step that touches the
// state and released around every departure (DepartDetached).
[[nodiscard]] NTSTATUS ApplyRequest(
    DeviceState* state,
    const WDFFILEOBJECT owner,
    const ARCEN_IDDCX_APPLY_REQUEST& request,
    ARCEN_IDDCX_TOPOLOGY_RESPONSE* response) noexcept {
    bool hadPrevious = false;
    ARCEN_IDDCX_APPLY_REQUEST previous{};
    WDFFILEOBJECT previousOwner = nullptr;
    Departures departures;
    {
        DeviceLock lock(state);
        if (state->AdapterState != ARCEN_IDDCX_ADAPTER_READY ||
            state->AdapterObject == nullptr) {
            return STATUS_DEVICE_NOT_READY;
        }
        if (state->Owner != nullptr && state->Owner != owner) {
            return STATUS_DEVICE_BUSY;
        }
        hadPrevious = state->HasActiveRequest;
        previous = state->ActiveRequest;
        previousOwner = state->Owner;
        departures = DetachAllLocked(state);
    }
    const NTSTATUS departure = DepartDetached(state, departures);
    if (!NT_SUCCESS(departure)) {
        return departure;
    }

    NTSTATUS status = STATUS_SUCCESS;
    {
        DeviceLock lock(state);
        state->Owner = owner;
        state->ActiveRequest = request;
        state->HasActiveRequest = true;
        state->ActiveGeneration = request.Generation;
        state->ActiveMonitorCount = request.MonitorCount;
        IDARG_IN_ADAPTERSETRENDERADAPTER render{};
        render.PreferredRenderAdapter =
            ToWindowsLuid(request.RenderAdapter);
        IddCxAdapterSetRenderAdapter(state->AdapterObject,
                                    &render);

        for (uint32_t index = 0; index < request.MonitorCount;
             ++index) {
            status = ArriveMonitorLocked(state,
                                        request.Monitors[index]);
            if (!NT_SUCCESS(status)) {
                break;
            }
        }
        if (NT_SUCCESS(status)) {
            status = ApplyDisplayConfigLocked(state, request);
        }
        if (NT_SUCCESS(status)) {
            response->RollbackStatus = STATUS_SUCCESS;
            return STATUS_SUCCESS;
        }
        departures = DetachAllLocked(state);
    }
    // Nothing arrives again unless every monitor of the failed apply
    // departed. One that did not stays in its slot and its failure is the
    // rollback status; the caller keeps the topology, so its remove, its
    // next apply or its handle cleanup departs that monitor again.
    NTSTATUS rollbackStatus = DepartDetached(state, departures);
    if (!NT_SUCCESS(rollbackStatus)) {
        DeviceLock lock(state);
        state->Owner = owner;
    } else if (hadPrevious) {
        departures = {};
        {
            DeviceLock lock(state);
            state->Owner = previousOwner;
            state->ActiveRequest = previous;
            state->HasActiveRequest = true;
            state->ActiveGeneration = previous.Generation;
            state->ActiveMonitorCount = previous.MonitorCount;
            IDARG_IN_ADAPTERSETRENDERADAPTER restoreRender{};
            restoreRender.PreferredRenderAdapter =
                ToWindowsLuid(previous.RenderAdapter);
            IddCxAdapterSetRenderAdapter(state->AdapterObject,
                                        &restoreRender);
            for (uint32_t index = 0;
                 index < previous.MonitorCount; ++index) {
                rollbackStatus = ArriveMonitorLocked(
                    state, previous.Monitors[index]);
                if (!NT_SUCCESS(rollbackStatus)) {
                    break;
                }
            }
            if (NT_SUCCESS(rollbackStatus)) {
                rollbackStatus =
                    ApplyDisplayConfigLocked(state, previous);
            }
            if (!NT_SUCCESS(rollbackStatus)) {
                departures = DetachAllLocked(state);
            }
        }
        if (!NT_SUCCESS(DepartDetached(state, departures))) {
            DeviceLock lock(state);
            state->Owner = owner;
        } else if (!NT_SUCCESS(rollbackStatus)) {
            DeviceLock lock(state);
            state->Owner = nullptr;
        }
    } else {
        DeviceLock lock(state);
        state->Owner = nullptr;
    }
    response->RollbackStatus = rollbackStatus;
    return status;
}

void FillResponseLocked(
    const DeviceState* state,
    ARCEN_IDDCX_TOPOLOGY_RESPONSE* response) noexcept {
    response->Size = sizeof(*response);
    response->AbiVersion = ARCEN_IDDCX_ABI_VERSION;
    response->Generation = state->ActiveGeneration;
    response->MonitorCount = state->ActiveMonitorCount;
    for (size_t index = 0; index < state->Slots.size();
         ++index) {
        response->Bindings[index] =
            state->Slots[index].Binding;
    }
}

[[nodiscard]] bool CopyDescriptorByEdid(
    const IDDCX_MONITOR_DESCRIPTION& description,
    ARCEN_IDDCX_MONITOR_DESCRIPTOR* descriptor) noexcept {
    if (descriptor == nullptr) {
        return false;
    }
    if (description.Type !=
            IDDCX_MONITOR_DESCRIPTION_TYPE_EDID ||
        description.DataSize != ARCEN_IDDCX_EDID_BYTES ||
        description.pData == nullptr) {
        return false;
    }
    DeviceState* state = GlobalState;
    if (state == nullptr) {
        return false;
    }
    DeviceLock lock(state);
    for (const auto& slot : state->Slots) {
        if (slot.MonitorObject != nullptr &&
            std::memcmp(slot.Descriptor.Edid,
                        description.pData,
                        ARCEN_IDDCX_EDID_BYTES) == 0) {
            *descriptor = slot.Descriptor;
            return true;
        }
    }
    return false;
}

[[nodiscard]] NTSTATUS CopyMonitorModes(
    const ARCEN_IDDCX_MONITOR_DESCRIPTOR& descriptor,
    const UINT inputCount,
    IDDCX_MONITOR_MODE* modes,
    UINT* outputCount,
    UINT* preferredIndex,
    const IDDCX_MONITOR_MODE_ORIGIN origin) noexcept {
    *outputCount = descriptor.ModeCount;
    *preferredIndex = descriptor.PreferredModeIndex;
    if (inputCount == 0 || modes == nullptr) {
        return STATUS_SUCCESS;
    }
    if (inputCount < descriptor.ModeCount) {
        *outputCount = 0;
        return STATUS_BUFFER_TOO_SMALL;
    }
    for (UINT index = 0; index < descriptor.ModeCount;
         ++index) {
        modes[index] = {};
        modes[index].Size = sizeof(modes[index]);
        modes[index].Origin = origin;
        modes[index].MonitorVideoSignalInfo =
            BuildSignalInfo(descriptor.Modes[index], 0);
    }
    return STATUS_SUCCESS;
}

[[nodiscard]] NTSTATUS CopyTargetModes(
    const ARCEN_IDDCX_MONITOR_DESCRIPTOR& descriptor,
    const UINT inputCount,
    IDDCX_TARGET_MODE* modes,
    UINT* outputCount) noexcept {
    *outputCount = descriptor.ModeCount;
    if (inputCount == 0 || modes == nullptr) {
        return STATUS_SUCCESS;
    }
    if (inputCount < descriptor.ModeCount) {
        *outputCount = 0;
        return STATUS_BUFFER_TOO_SMALL;
    }
    for (UINT index = 0; index < descriptor.ModeCount;
         ++index) {
        modes[index] = {};
        modes[index].Size = sizeof(modes[index]);
        const auto signal =
            BuildSignalInfo(descriptor.Modes[index], 1);
        modes[index].TargetVideoSignalInfo
            .targetVideoSignalInfo = signal;
        modes[index].RequiredBandwidth =
            signal.pixelRate;
    }
    return STATUS_SUCCESS;
}

void CompleteRequest(const WDFREQUEST request,
                     const NTSTATUS status,
                     const size_t information = 0) noexcept {
    WdfRequestCompleteWithInformation(request, status,
                                      information);
}

}  // namespace

extern "C" NTSTATUS DriverEntry(
    PDRIVER_OBJECT driverObject,
    PUNICODE_STRING registryPath) {
    WDF_DRIVER_CONFIG config;
    WDF_DRIVER_CONFIG_INIT(&config, ArcenIddCxDeviceAdd);
    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    return WdfDriverCreate(driverObject, registryPath,
                           &attributes, &config,
                           WDF_NO_HANDLE);
}

NTSTATUS ArcenIddCxDeviceAdd(
    WDFDRIVER,
    PWDFDEVICE_INIT deviceInit) {
    IDD_CX_CLIENT_CONFIG clientConfig;
    IDD_CX_CLIENT_CONFIG_INIT(&clientConfig);
    clientConfig.EvtIddCxDeviceIoControl =
        ArcenIddCxDeviceIoControl;
    clientConfig.EvtIddCxParseMonitorDescription =
        ArcenIddCxParseMonitorDescription;
    clientConfig.EvtIddCxAdapterInitFinished =
        ArcenIddCxAdapterInitFinished;
    clientConfig.EvtIddCxAdapterCommitModes =
        ArcenIddCxAdapterCommitModes;
    clientConfig.EvtIddCxMonitorGetDefaultDescriptionModes =
        ArcenIddCxMonitorGetDefaultDescriptionModes;
    clientConfig.EvtIddCxMonitorQueryTargetModes =
        ArcenIddCxMonitorQueryTargetModes;
    clientConfig.EvtIddCxMonitorAssignSwapChain =
        ArcenIddCxMonitorAssignSwapChain;
    clientConfig.EvtIddCxMonitorUnassignSwapChain =
        ArcenIddCxMonitorUnassignSwapChain;

    NTSTATUS status =
        IddCxDeviceInitConfig(deviceInit, &clientConfig);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_PNPPOWER_EVENT_CALLBACKS powerCallbacks;
    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&powerCallbacks);
    powerCallbacks.EvtDeviceD0Entry =
        ArcenIddCxDeviceD0Entry;
    powerCallbacks.EvtDeviceD0Exit =
        ArcenIddCxDeviceD0Exit;
    WdfDeviceInitSetPnpPowerEventCallbacks(
        deviceInit, &powerCallbacks);

    WDF_FILEOBJECT_CONFIG fileConfig;
    WDF_FILEOBJECT_CONFIG_INIT(&fileConfig, nullptr, nullptr,
                               ArcenIddCxFileCleanup);
    WDF_OBJECT_ATTRIBUTES fileAttributes;
    WDF_OBJECT_ATTRIBUTES_INIT(&fileAttributes);
    WdfDeviceInitSetFileObjectConfig(deviceInit, &fileConfig,
                                     &fileAttributes);

    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes,
                                            DeviceContext);
    attributes.EvtCleanupCallback =
        ArcenIddCxDeviceCleanup;
    WDFDEVICE device = nullptr;
    status = WdfDeviceCreate(&deviceInit, &attributes,
                             &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    auto* state =
        new (std::nothrow) DeviceState(device);
    if (state == nullptr) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    ArcenGetDeviceContext(device)->State = state;
    GlobalState = state;

    // Parented to the device, so the framework flushes it before the
    // device's cleanup frees the state.
    WDF_WORKITEM_CONFIG retireConfig;
    WDF_WORKITEM_CONFIG_INIT(&retireConfig, ArcenIddCxRetireMonitors);
    retireConfig.AutomaticSerialization = FALSE;
    WDF_OBJECT_ATTRIBUTES retireAttributes;
    WDF_OBJECT_ATTRIBUTES_INIT(&retireAttributes);
    retireAttributes.ParentObject = device;
    status = WdfWorkItemCreate(&retireConfig, &retireAttributes,
                               &state->RetireWork);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    DECLARE_CONST_UNICODE_STRING(
        symbolicLink,
        L"\\DosDevices\\Global\\ArcenIddCx");
    status = WdfDeviceCreateSymbolicLink(device,
                                         &symbolicLink);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    status = WdfDeviceCreateDeviceInterface(
        device, &GUID_DEVINTERFACE_ARCEN_IDDCX_CONTROL,
        nullptr);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    return IddCxDeviceInitialize(device);
}

void ArcenIddCxDeviceCleanup(
    WDFOBJECT object) {
    const WDFDEVICE device =
        static_cast<WDFDEVICE>(object);
    auto* context = ArcenGetDeviceContext(device);
    DeviceState* state =
        context == nullptr ? nullptr : context->State;
    if (state == nullptr) {
        return;
    }
    {
        TopologyLock topology(state);
        (void)DepartAll(state, arcen::iddcx::TopologyEnd::Withdrawn);
    }
    if (GlobalState == state) {
        GlobalState = nullptr;
    }
    context->State = nullptr;
    delete state;
}

NTSTATUS ArcenIddCxDeviceD0Entry(
    WDFDEVICE device,
    WDF_POWER_DEVICE_STATE) {
    DeviceState* state = StateFromDevice(device);
    if (state == nullptr) {
        return STATUS_INVALID_DEVICE_STATE;
    }
    DeviceLock lock(state);
    if (state->AdapterState ==
        ARCEN_IDDCX_ADAPTER_READY) {
        return STATUS_SUCCESS;
    }
    if (state->AdapterState ==
        ARCEN_IDDCX_ADAPTER_INITIALIZING) {
        return STATUS_DEVICE_BUSY;
    }
    state->AdapterState =
        ARCEN_IDDCX_ADAPTER_INITIALIZING;

    IDDCX_ENDPOINT_VERSION hardwareVersion{};
    hardwareVersion.Size = sizeof(hardwareVersion);
    hardwareVersion.MajorVer = 1;
    IDDCX_ENDPOINT_VERSION firmwareVersion{};
    firmwareVersion.Size = sizeof(firmwareVersion);
    firmwareVersion.MajorVer = 1;

    IDDCX_ADAPTER_CAPS caps{};
    caps.Size = sizeof(caps);
    caps.Flags = IDDCX_ADAPTER_FLAGS_USE_SMALLEST_MODE;
    caps.MaxDisplayPipelineRate = UINT64_MAX;
    caps.MaxMonitorsSupported =
        ARCEN_IDDCX_MAX_MONITORS;
    caps.EndPointDiagnostics.Size =
        sizeof(caps.EndPointDiagnostics);
    caps.EndPointDiagnostics.TransmissionType =
        IDDCX_TRANSMISSION_TYPE_NETWORK_OTHER;
    caps.EndPointDiagnostics.pEndPointModelName =
        EndpointModel;
    caps.EndPointDiagnostics
        .pEndPointManufacturerName =
        EndpointManufacturer;
    caps.EndPointDiagnostics.pHardwareVersion =
        &hardwareVersion;
    caps.EndPointDiagnostics.pFirmwareVersion =
        &firmwareVersion;
    caps.EndPointDiagnostics.GammaSupport =
        IDDCX_FEATURE_IMPLEMENTATION_NONE;

    IDARG_IN_ADAPTER_INIT input{};
    input.WdfDevice = device;
    input.pCaps = &caps;
    input.ObjectAttributes = nullptr;
    IDARG_OUT_ADAPTER_INIT output{};
    const NTSTATUS status =
        IddCxAdapterInitAsync(&input, &output);
    if (NT_SUCCESS(status)) {
        state->AdapterObject = output.AdapterObject;
    } else {
        state->AdapterState =
            ARCEN_IDDCX_ADAPTER_FAILED;
    }
    return status;
}

NTSTATUS ArcenIddCxDeviceD0Exit(
    WDFDEVICE device,
    WDF_POWER_DEVICE_STATE) {
    DeviceState* state = StateFromDevice(device);
    if (state == nullptr) {
        return STATUS_SUCCESS;
    }
    TopologyLock topology(state);
    (void)DepartAll(state, arcen::iddcx::TopologyEnd::Withdrawn);
    return STATUS_SUCCESS;
}

void ArcenIddCxFileCleanup(
    WDFFILEOBJECT fileObject) {
    const WDFDEVICE device =
        WdfFileObjectGetDevice(fileObject);
    DeviceState* state = StateFromDevice(device);
    if (state == nullptr) {
        return;
    }
    // The final cleanup gives up the handle's ownership even when a
    // departure fails: the undeparted monitor stays on its connector and the
    // next apply, from any handle, departs it first.
    TopologyLock topology(state);
    (void)DepartAll(state, arcen::iddcx::TopologyEnd::OwnerClosed,
                    fileObject);
}

void ArcenIddCxDeviceIoControl(
    WDFDEVICE device,
    WDFREQUEST request,
    size_t outputBufferLength,
    size_t inputBufferLength,
    ULONG ioControlCode) {
    DeviceState* state = StateFromDevice(device);
    if (state == nullptr) {
        CompleteRequest(request,
                        STATUS_INVALID_DEVICE_STATE);
        return;
    }

    if (ioControlCode ==
        ARCEN_IDDCX_IOCTL_GET_CAPABILITIES) {
        if (outputBufferLength <
            sizeof(ARCEN_IDDCX_CAPABILITIES)) {
            CompleteRequest(request,
                            STATUS_BUFFER_TOO_SMALL);
            return;
        }
        ARCEN_IDDCX_CAPABILITIES* output = nullptr;
        size_t length = 0;
        const NTSTATUS retrieve =
            WdfRequestRetrieveOutputBuffer(
                request, sizeof(*output),
                reinterpret_cast<void**>(&output), &length);
        if (!NT_SUCCESS(retrieve)) {
            CompleteRequest(request, retrieve);
            return;
        }
        TopologyLock topology(state);
        DeviceLock lock(state);
        *output = {};
        output->Size = sizeof(*output);
        output->AbiVersion =
            ARCEN_IDDCX_ABI_VERSION;
        output->DriverVersion =
            ARCEN_IDDCX_DRIVER_VERSION;
        output->Flags =
            ARCEN_IDDCX_REQUIRED_CAPABILITIES;
        output->MaxMonitors =
            ARCEN_IDDCX_MAX_MONITORS;
        output->MaxModesPerMonitor =
            ARCEN_IDDCX_MAX_MODES_PER_MONITOR;
        output->MinWidth = ARCEN_IDDCX_MIN_WIDTH;
        output->MaxWidth = ARCEN_IDDCX_MAX_WIDTH;
        output->MinHeight = ARCEN_IDDCX_MIN_HEIGHT;
        output->MaxHeight = ARCEN_IDDCX_MAX_HEIGHT;
        output->MinRefreshMillihz =
            ARCEN_IDDCX_MIN_REFRESH_MILLIHZ;
        output->MaxRefreshMillihz =
            ARCEN_IDDCX_MAX_REFRESH_MILLIHZ;
        output->AdapterState = state->AdapterState;
        output->ActiveGeneration =
            state->ActiveGeneration;
        output->ActiveMonitorCount =
            state->ActiveMonitorCount;
        CompleteRequest(request, STATUS_SUCCESS,
                        sizeof(*output));
        return;
    }

    if (ioControlCode ==
        ARCEN_IDDCX_IOCTL_QUERY_STATUS) {
        if (outputBufferLength <
            sizeof(ARCEN_IDDCX_STATUS_RESPONSE)) {
            CompleteRequest(request,
                            STATUS_BUFFER_TOO_SMALL);
            return;
        }
        ARCEN_IDDCX_STATUS_RESPONSE* output = nullptr;
        size_t length = 0;
        const NTSTATUS retrieve =
            WdfRequestRetrieveOutputBuffer(
                request, sizeof(*output),
                reinterpret_cast<void**>(&output), &length);
        if (!NT_SUCCESS(retrieve)) {
            CompleteRequest(request, retrieve);
            return;
        }
        *output = {};
        TopologyLock topology(state);
        DeviceLock lock(state);
        FillResponseLocked(state, output);
        output->OperationStatus = STATUS_SUCCESS;
        output->RollbackStatus = STATUS_SUCCESS;
        CompleteRequest(request, STATUS_SUCCESS,
                        sizeof(*output));
        return;
    }

    if (ioControlCode ==
        ARCEN_IDDCX_IOCTL_APPLY_TOPOLOGY) {
        if (inputBufferLength !=
                sizeof(ARCEN_IDDCX_APPLY_REQUEST) ||
            outputBufferLength <
                sizeof(ARCEN_IDDCX_TOPOLOGY_RESPONSE)) {
            CompleteRequest(request,
                            STATUS_INFO_LENGTH_MISMATCH);
            return;
        }
        ARCEN_IDDCX_APPLY_REQUEST* input = nullptr;
        ARCEN_IDDCX_TOPOLOGY_RESPONSE* output = nullptr;
        size_t length = 0;
        NTSTATUS retrieve =
            WdfRequestRetrieveInputBuffer(
                request, sizeof(*input),
                reinterpret_cast<void**>(&input), &length);
        if (!NT_SUCCESS(retrieve)) {
            CompleteRequest(request, retrieve);
            return;
        }
        retrieve = WdfRequestRetrieveOutputBuffer(
            request, sizeof(*output),
            reinterpret_cast<void**>(&output), &length);
        if (!NT_SUCCESS(retrieve)) {
            CompleteRequest(request, retrieve);
            return;
        }
        const auto validation =
            arcen::iddcx::ValidateApplyRequest(*input);
        if (!validation.Ok()) {
            CompleteRequest(request,
                            STATUS_INVALID_PARAMETER);
            return;
        }
        *output = {};
        TopologyLock topology(state);
        const NTSTATUS operation = ApplyRequest(
            state, WdfRequestGetFileObject(request),
            *input, output);
        DeviceLock lock(state);
        FillResponseLocked(state, output);
        output->OperationStatus = operation;
        CompleteRequest(request, STATUS_SUCCESS,
                        sizeof(*output));
        return;
    }

    if (ioControlCode ==
        ARCEN_IDDCX_IOCTL_REMOVE_TOPOLOGY) {
        if (inputBufferLength !=
                sizeof(ARCEN_IDDCX_REMOVE_REQUEST) ||
            outputBufferLength <
                sizeof(ARCEN_IDDCX_TOPOLOGY_RESPONSE)) {
            CompleteRequest(request,
                            STATUS_INFO_LENGTH_MISMATCH);
            return;
        }
        ARCEN_IDDCX_REMOVE_REQUEST* input = nullptr;
        ARCEN_IDDCX_TOPOLOGY_RESPONSE* output = nullptr;
        size_t length = 0;
        NTSTATUS retrieve =
            WdfRequestRetrieveInputBuffer(
                request, sizeof(*input),
                reinterpret_cast<void**>(&input), &length);
        if (!NT_SUCCESS(retrieve)) {
            CompleteRequest(request, retrieve);
            return;
        }
        retrieve = WdfRequestRetrieveOutputBuffer(
            request, sizeof(*output),
            reinterpret_cast<void**>(&output), &length);
        if (!NT_SUCCESS(retrieve)) {
            CompleteRequest(request, retrieve);
            return;
        }
        if (input->Size != sizeof(*input) ||
            input->AbiVersion !=
                ARCEN_IDDCX_ABI_VERSION) {
            CompleteRequest(request,
                            STATUS_INVALID_PARAMETER);
            return;
        }
        *output = {};
        TopologyLock topology(state);
        const WDFFILEOBJECT caller =
            WdfRequestGetFileObject(request);
        NTSTATUS operation = STATUS_SUCCESS;
        Departures departures;
        {
            DeviceLock lock(state);
            switch (arcen::iddcx::DecideRemove(
                state->Owner == caller, input->Generation,
                state->ActiveGeneration)) {
            case arcen::iddcx::RemoveDecision::NotOwner:
                operation = STATUS_ACCESS_DENIED;
                break;
            case arcen::iddcx::RemoveDecision::StaleGeneration:
                operation = STATUS_REVISION_MISMATCH;
                break;
            case arcen::iddcx::RemoveDecision::Depart:
                departures = DetachAllLocked(state);
                break;
            }
        }
        if (NT_SUCCESS(operation)) {
            operation = DepartAndRelease(
                state, arcen::iddcx::TopologyEnd::Withdrawn, caller,
                departures);
        }
        DeviceLock lock(state);
        FillResponseLocked(state, output);
        output->OperationStatus = operation;
        output->RollbackStatus = operation;
        CompleteRequest(request, STATUS_SUCCESS,
                        sizeof(*output));
        return;
    }

    CompleteRequest(request,
                    STATUS_INVALID_DEVICE_REQUEST);
}

NTSTATUS ArcenIddCxParseMonitorDescription(
    const IDARG_IN_PARSEMONITORDESCRIPTION* input,
    IDARG_OUT_PARSEMONITORDESCRIPTION* output) {
    if (input == nullptr || output == nullptr) {
        return STATUS_INVALID_PARAMETER;
    }
    ARCEN_IDDCX_MONITOR_DESCRIPTOR descriptor{};
    if (!CopyDescriptorByEdid(input->MonitorDescription,
                              &descriptor)) {
        return STATUS_INVALID_PARAMETER;
    }
    return CopyMonitorModes(
        descriptor, input->MonitorModeBufferInputCount,
        input->pMonitorModes,
        &output->MonitorModeBufferOutputCount,
        &output->PreferredMonitorModeIdx,
        IDDCX_MONITOR_MODE_ORIGIN_MONITORDESCRIPTOR);
}

NTSTATUS ArcenIddCxAdapterInitFinished(
    IDDCX_ADAPTER adapter,
    const IDARG_IN_ADAPTER_INIT_FINISHED* input) {
    DeviceState* state = GlobalState;
    if (state == nullptr || input == nullptr) {
        return STATUS_INVALID_DEVICE_STATE;
    }
    DeviceLock lock(state);
    state->AdapterObject = adapter;
    state->AdapterState =
        NT_SUCCESS(input->AdapterInitStatus)
            ? ARCEN_IDDCX_ADAPTER_READY
            : ARCEN_IDDCX_ADAPTER_FAILED;
    return STATUS_SUCCESS;
}

NTSTATUS ArcenIddCxAdapterCommitModes(
    IDDCX_ADAPTER,
    const IDARG_IN_COMMITMODES*) {
    return STATUS_SUCCESS;
}

// IddCx documents no thread or serialization for the two mode callbacks
// (EVT_IDD_CX_MONITOR_GET_DEFAULT_DESCRIPTION_MODES,
// EVT_IDD_CX_MONITOR_QUERY_TARGET_MODES) relative to a departure on another
// thread, which resets the slot. Both answer from the descriptor in the
// monitor's own context, which no one writes after arrival.
NTSTATUS ArcenIddCxMonitorGetDefaultDescriptionModes(
    IDDCX_MONITOR monitor,
    const IDARG_IN_GETDEFAULTDESCRIPTIONMODES* input,
    IDARG_OUT_GETDEFAULTDESCRIPTIONMODES* output) {
    const auto context = ArcenGetMonitorContext(monitor);
    if (context == nullptr || input == nullptr ||
        output == nullptr) {
        return STATUS_INVALID_PARAMETER;
    }
    return CopyMonitorModes(
        context->Descriptor,
        input->DefaultMonitorModeBufferInputCount,
        input->pDefaultMonitorModes,
        &output->DefaultMonitorModeBufferOutputCount,
        &output->PreferredMonitorModeIdx,
        IDDCX_MONITOR_MODE_ORIGIN_DRIVER);
}

NTSTATUS ArcenIddCxMonitorQueryTargetModes(
    IDDCX_MONITOR monitor,
    const IDARG_IN_QUERYTARGETMODES* input,
    IDARG_OUT_QUERYTARGETMODES* output) {
    const auto context = ArcenGetMonitorContext(monitor);
    if (context == nullptr || input == nullptr ||
        output == nullptr) {
        return STATUS_INVALID_PARAMETER;
    }
    return CopyTargetModes(
        context->Descriptor,
        input->TargetModeBufferInputCount,
        input->pTargetModes,
        &output->TargetModeBufferOutputCount);
}

static void RecordSwapChainFailureLocked(MonitorSlot* slot,
                                         const NTSTATUS status) noexcept {
    slot->Binding.State = ARCEN_IDDCX_BINDING_FAILED;
    slot->Binding.Flags = 0;
    if (slot->SwapChainFailures < arcen::iddcx::MaxSwapChainAttempts) {
        ++slot->SwapChainFailures;
    }
    slot->LastSwapChainFailure =
        NT_SUCCESS(status) ? STATUS_UNSUCCESSFUL : status;
}

// IddCx bugchecks the driver for any assignment failure other than
// STATUS_GRAPHICS_INDIRECT_DISPLAY_ABANDON_SWAPCHAIN (EVT_IDD_CX_MONITOR_
// ASSIGN_SWAPCHAIN, Remarks, Windows 10 1903 on), so every refusal abandons
// the swapchain and the OS assigns a fresh one. Once a worker exists it owns
// the swapchain: the callback returns success and the worker deletes it,
// which also brings a fresh assignment. After MaxSwapChainAttempts
// consecutive failures on one monitor the swapchain is still abandoned, the
// binding reads failed, and the retire work item departs the monitor outside
// this callback, so the OS stops assigning it. The device lock is never held
// across a wait.
NTSTATUS ArcenIddCxMonitorAssignSwapChain(
    IDDCX_MONITOR monitor,
    const IDARG_IN_SETSWAPCHAIN* input) {
    MonitorSlot* slot = SlotFromMonitor(monitor);
    const auto context = ArcenGetMonitorContext(monitor);
    if (slot == nullptr || context == nullptr ||
        context->State == nullptr || input == nullptr) {
        return STATUS_INVALID_PARAMETER;
    }
    DeviceState* state = context->State;
    SwapChainPump* previous = nullptr;
    NTSTATUS refusal = STATUS_SUCCESS;
    bool retire = false;
    {
        DeviceLock lock(state);
        if (slot->MonitorObject != monitor) {
            return STATUS_GRAPHICS_INDIRECT_DISPLAY_ABANDON_SWAPCHAIN;
        }
        previous = slot->Pump;
        slot->Pump = nullptr;
        slot->Binding.Flags = 0;
        const auto assignment = arcen::iddcx::DecideSwapChainAssignment(
            slot->SwapChainFailures,
            LuidEquals(input->RenderAdapterLuid,
                       state->ActiveRequest.RenderAdapter));
        if (assignment ==
            arcen::iddcx::SwapChainAssignment::AbandonAndRetire) {
            slot->Binding.State = ARCEN_IDDCX_BINDING_FAILED;
            slot->RetirePending = true;
            retire = state->RetireWork != nullptr;
            refusal =
                STATUS_GRAPHICS_INDIRECT_DISPLAY_ABANDON_SWAPCHAIN;
        } else if (assignment ==
                   arcen::iddcx::SwapChainAssignment::
                       AbandonForRenderAdapter) {
            slot->Binding.ActualRenderAdapter =
                ToContractLuid(input->RenderAdapterLuid);
            RecordSwapChainFailureLocked(
                slot, STATUS_DEVICE_CONFIGURATION_ERROR);
            // Ask again for the requested adapter before the OS builds
            // the next swapchain.
            if (state->AdapterObject != nullptr &&
                state->HasActiveRequest) {
                IDARG_IN_ADAPTERSETRENDERADAPTER render{};
                render.PreferredRenderAdapter =
                    ToWindowsLuid(state->ActiveRequest.RenderAdapter);
                IddCxAdapterSetRenderAdapter(state->AdapterObject,
                                            &render);
            }
            refusal =
                STATUS_GRAPHICS_INDIRECT_DISPLAY_ABANDON_SWAPCHAIN;
        }
    }
    if (previous != nullptr) {
        previous->Retire(SwapChainStopTimeoutMs);
    }
    if (retire) {
        WdfWorkItemEnqueue(state->RetireWork);
    }
    if (!NT_SUCCESS(refusal)) {
        return refusal;
    }

    auto* pump = new (std::nothrow) SwapChainPump(
        input->hSwapChain, input->hNextSurfaceAvailable,
        input->RenderAdapterLuid);
    if (pump == nullptr) {
        DeviceLock lock(state);
        if (slot->MonitorObject == monitor) {
            RecordSwapChainFailureLocked(
                slot, STATUS_INSUFFICIENT_RESOURCES);
        }
        return STATUS_GRAPHICS_INDIRECT_DISPLAY_ABANDON_SWAPCHAIN;
    }
    NTSTATUS status = STATUS_SUCCESS;
    const auto outcome = pump->Start(&status);

    DeviceLock lock(state);
    const bool current = slot->MonitorObject == monitor;
    if (outcome == SwapChainPump::StartOutcome::Running && current) {
        slot->Pump = pump;
        slot->SwapChainFailures = 0;
        slot->LastSwapChainFailure = STATUS_SUCCESS;
        slot->Binding.ActualRenderAdapter =
            ToContractLuid(input->RenderAdapterLuid);
        slot->Binding.Flags =
            ARCEN_IDDCX_BINDING_SWAPCHAIN_READY |
            ARCEN_IDDCX_BINDING_RENDER_ADAPTER_MATCHED;
        slot->Binding.State =
            ARCEN_IDDCX_BINDING_PRESENT;
        return STATUS_SUCCESS;
    }
    if (current) {
        RecordSwapChainFailureLocked(slot, status);
    }
    pump->Retire(0);
    return outcome == SwapChainPump::StartOutcome::NotStarted
               ? STATUS_GRAPHICS_INDIRECT_DISPLAY_ABANDON_SWAPCHAIN
               : STATUS_SUCCESS;
}

NTSTATUS ArcenIddCxMonitorUnassignSwapChain(
    IDDCX_MONITOR monitor) {
    MonitorSlot* slot = SlotFromMonitor(monitor);
    const auto context = ArcenGetMonitorContext(monitor);
    if (slot == nullptr || context == nullptr ||
        context->State == nullptr) {
        return STATUS_INVALID_PARAMETER;
    }
    SwapChainPump* pump = nullptr;
    {
        DeviceLock lock(context->State);
        if (slot->MonitorObject != monitor) {
            return STATUS_SUCCESS;
        }
        pump = slot->Pump;
        slot->Pump = nullptr;
        slot->Binding.Flags = 0;
        slot->Binding.ActualRenderAdapter = {};
    }
    if (pump != nullptr) {
        pump->Retire(SwapChainStopTimeoutMs);
    }
    return STATUS_SUCCESS;
}

// Departs every monitor that exhausted its swapchain attempts. It runs as a
// work item because a monitor must not be departed from its own assignment
// callback. The slot is released under the device lock and the monitor
// departed outside it, through the common path (DepartDetached); the
// binding stays failed so the service reads why. The topology lock is held
// from before the slot is released until the monitor has departed, so an
// apply cannot find the connector free and arrive a new monitor on it while
// the old one is still present. A departure that fails gives the monitor
// back to its slot with that status, as every departure does: the
// connector stays taken, and the next apply, remove or adapter stop departs
// it again first and refuses to arrive anything while that fails.
void ArcenIddCxRetireMonitors(WDFWORKITEM workItem) {
    DeviceState* state = StateFromDevice(
        static_cast<WDFDEVICE>(WdfWorkItemGetParentObject(workItem)));
    if (state == nullptr) {
        return;
    }
    TopologyLock topology(state);
    Departures departures;
    std::array<SwapChainPump*, ARCEN_IDDCX_MAX_MONITORS> pumps{};
    {
        DeviceLock lock(state);
        for (size_t index = 0; index < state->Slots.size(); ++index) {
            auto& slot = state->Slots[index];
            if (!slot.RetirePending) {
                continue;
            }
            slot.RetirePending = false;
            departures.Monitors[index] = slot.MonitorObject;
            pumps[index] = slot.Pump;
            slot.MonitorObject = nullptr;
            slot.Pump = nullptr;
            slot.Binding.State = ARCEN_IDDCX_BINDING_FAILED;
            slot.Binding.Flags = 0;
        }
    }
    for (auto* pump : pumps) {
        if (pump != nullptr) {
            pump->Retire(SwapChainStopTimeoutMs);
        }
    }
    (void)DepartDetached(state, departures);
}
