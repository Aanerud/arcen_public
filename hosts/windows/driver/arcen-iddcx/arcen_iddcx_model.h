// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#pragma once

#include "arcen_iddcx_contract.h"

#include <array>
#include <cstddef>
#include <cstdint>

namespace arcen::iddcx {

enum class ValidationError : uint32_t {
    None = 0,
    InvalidSize,
    InvalidAbi,
    InvalidGeneration,
    InvalidRenderAdapter,
    InvalidFlags,
    InvalidMonitorCount,
    DuplicateConnector,
    InvalidPrimaryCount,
    InvalidModeCount,
    InvalidPreferredMode,
    InvalidMode,
    InvalidRotation,
    InvalidEdid,
};

struct ValidationResult {
    ValidationError Error;
    uint32_t ConnectorIndex;

    [[nodiscard]] bool Ok() const noexcept {
        return Error == ValidationError::None;
    }
};

[[nodiscard]] bool EdidChecksumValid(const uint8_t* bytes, size_t length) noexcept;
[[nodiscard]] ValidationResult ValidateApplyRequest(
    const ARCEN_IDDCX_APPLY_REQUEST& request) noexcept;

enum class AdapterState : uint32_t {
    NotStarted = ARCEN_IDDCX_ADAPTER_NOT_STARTED,
    Initializing = ARCEN_IDDCX_ADAPTER_INITIALIZING,
    Ready = ARCEN_IDDCX_ADAPTER_READY,
    Failed = ARCEN_IDDCX_ADAPTER_FAILED,
};

enum class MonitorState : uint32_t {
    Absent = ARCEN_IDDCX_BINDING_ABSENT,
    Arriving = ARCEN_IDDCX_BINDING_ARRIVING,
    Present = ARCEN_IDDCX_BINDING_PRESENT,
    Departing = ARCEN_IDDCX_BINDING_DEPARTING,
    Failed = ARCEN_IDDCX_BINDING_FAILED,
};

// Consecutive swapchains a monitor may fail to bring up before the driver
// retires the monitor instead of asking the OS for another one.
inline constexpr uint32_t MaxSwapChainAttempts = 3;

// What EvtIddCxMonitorAssignSwapChain does with a new swapchain. Every
// refusal returns STATUS_GRAPHICS_INDIRECT_DISPLAY_ABANDON_SWAPCHAIN: since
// Windows 10 1903 IddCx bugchecks a driver whose callback reports any other
// error.
enum class SwapChainAssignment : uint32_t {
    // Bring up a pump worker for it.
    Build,
    // Abandon it and ask the OS for one on the requested render adapter.
    AbandonForRenderAdapter,
    // Abandon it and depart the monitor outside the callback, so the OS
    // stops assigning swapchains a monitor cannot bring up.
    AbandonAndRetire,
};

[[nodiscard]] SwapChainAssignment DecideSwapChainAssignment(
    uint32_t consecutiveFailures,
    bool renderAdapterMatches) noexcept;

// Departs every monitor a topology change took out of its connector
// (`detached[i]` is connector i's monitor, or a null handle). A monitor the
// OS did not release goes back to its connector through
// `keep(index, monitor, status)`, so the connector stays taken and the next
// change departs it again first: a monitor is never forgotten, however many
// of its departures fail. Returns the first failure, or `success` when every
// monitor departed; the caller arrives nothing on any connector unless it
// gets `success`.
template <typename Monitor, typename Status, size_t Count, typename Depart,
          typename Succeeded, typename Keep>
[[nodiscard]] Status DepartDetachedMonitors(
    const std::array<Monitor, Count>& detached, const Status success,
    Depart&& depart, Succeeded&& succeeded, Keep&& keep) {
    Status first = success;
    for (size_t index = 0; index < Count; ++index) {
        if (detached[index] == Monitor{}) {
            continue;
        }
        const Status status = depart(detached[index]);
        if (succeeded(status)) {
            continue;
        }
        keep(index, detached[index], status);
        if (succeeded(first)) {
            first = status;
        }
    }
    return first;
}

// What a REMOVE_TOPOLOGY request does.
enum class RemoveDecision : uint32_t {
    // Detach and depart the topology (STATUS_SUCCESS so far).
    Depart,
    // The caller does not own the topology (STATUS_ACCESS_DENIED).
    NotOwner,
    // The caller named a generation other than the active one
    // (STATUS_REVISION_MISMATCH).
    StaleGeneration,
};

// Only the topology's owner removes it. Generation 0 removes whatever is
// there; another generation must be the active one, unless none is active:
// then the owner holds only monitors a failed departure left on their
// connectors, and its retry, which still names the generation it applied,
// departs them.
[[nodiscard]] RemoveDecision DecideRemove(bool callerOwns,
                                          uint32_t requestedGeneration,
                                          uint32_t activeGeneration) noexcept;

// Why a topology ends.
enum class TopologyEnd : uint32_t {
    // REMOVE, adapter stop or device cleanup: the owner's handle is still
    // open and can remove the topology again.
    Withdrawn,
    // The owner's final file cleanup: the handle is gone, and nothing it
    // owned can be retried by it.
    OwnerClosed,
};

// Whether ending a topology releases its owner. A withdrawn topology keeps
// its owner until every monitor departed, so the owner's REMOVE or handle
// close departs what the OS kept. A closed handle always gives up the
// ownership: kept, it would refuse every other handle's apply
// (STATUS_DEVICE_BUSY) for good, since no handle could ever close again. A
// monitor the OS kept stays on its connector either way, and the next apply,
// from any handle, departs it first.
[[nodiscard]] bool ReleasesOwner(TopologyEnd end, bool allDeparted) noexcept;

// Ends a topology (REMOVE, the owner's handle cleanup, adapter stop, device
// cleanup): departs what `detached` took out of the connectors
// (`depart(detached)` returns the first failure) and releases the owner
// through `release()` when ReleasesOwner says so.
template <typename Status, typename Departures, typename Depart,
          typename Succeeded, typename Release>
[[nodiscard]] Status DepartThenRelease(const TopologyEnd end,
                                       const Departures& detached,
                                       Depart&& depart, Succeeded&& succeeded,
                                       Release&& release) {
    const Status status = depart(detached);
    if (ReleasesOwner(end, succeeded(status))) {
        release();
    }
    return status;
}

class LifecycleModel final {
public:
    LifecycleModel() noexcept;

    [[nodiscard]] AdapterState Adapter() const noexcept;
    [[nodiscard]] uint32_t ActiveGeneration() const noexcept;
    [[nodiscard]] uint32_t ActiveMonitorCount() const noexcept;
    [[nodiscard]] MonitorState Monitor(uint32_t connectorIndex) const noexcept;

    bool BeginAdapterInitialization() noexcept;
    void FinishAdapterInitialization(bool success) noexcept;
    bool BeginApply(uint32_t generation, uint32_t monitorCount) noexcept;
    bool MarkMonitorPresent(uint32_t connectorIndex) noexcept;
    bool CommitApply() noexcept;
    bool BeginRemove(uint32_t generation, bool allowAnyGeneration) noexcept;
    bool MarkMonitorAbsent(uint32_t connectorIndex) noexcept;
    bool CommitRemove() noexcept;
    void FailApplyAndRestore(uint32_t previousGeneration,
                             const std::array<MonitorState,
                                              ARCEN_IDDCX_MAX_MONITORS>& previous) noexcept;

private:
    AdapterState adapter_;
    uint32_t activeGeneration_;
    uint32_t pendingGeneration_;
    uint32_t pendingMonitorCount_;
    std::array<MonitorState, ARCEN_IDDCX_MAX_MONITORS> monitors_;
};

}  // namespace arcen::iddcx
