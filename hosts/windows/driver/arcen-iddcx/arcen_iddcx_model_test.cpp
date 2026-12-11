// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#include "arcen_iddcx_model.h"

#include <array>
#include <cassert>
#include <cstdint>
#include <iostream>

namespace {

ARCEN_IDDCX_APPLY_REQUEST Request(const uint32_t monitorCount) {
    ARCEN_IDDCX_APPLY_REQUEST request{};
    request.Size = sizeof(request);
    request.AbiVersion = ARCEN_IDDCX_ABI_VERSION;
    request.Generation = 7;
    request.MonitorCount = monitorCount;
    request.RenderAdapter.LowPart = 42;
    request.Flags = ARCEN_IDDCX_APPLY_REPLACE_TOPOLOGY |
                    ARCEN_IDDCX_APPLY_REQUIRE_RENDER_ADAPTER;
    for (uint32_t index = 0; index < monitorCount; ++index) {
        auto& monitor = request.Monitors[index];
        monitor.ConnectorIndex = index;
        monitor.Flags = index == 0 ? ARCEN_IDDCX_MONITOR_PRIMARY : 0;
        monitor.ModeCount = 1;
        monitor.Modes[0] = {1920, 1080, 60000};
        monitor.Edid[0] = 0x00;
        for (size_t header = 1; header < 7; ++header) {
            monitor.Edid[header] = 0xff;
        }
        monitor.Edid[7] = 0x00;
        uint8_t checksum = 0;
        for (size_t byte = 0; byte < ARCEN_IDDCX_EDID_BYTES - 1;
             ++byte) {
            checksum = static_cast<uint8_t>(
                checksum + monitor.Edid[byte]);
        }
        monitor.Edid[ARCEN_IDDCX_EDID_BYTES - 1] =
            static_cast<uint8_t>(0u - checksum);
    }
    return request;
}

void ValidateOneThroughFour() {
    for (uint32_t count = 1; count <= ARCEN_IDDCX_MAX_MONITORS;
         ++count) {
        const auto request = Request(count);
        assert(arcen::iddcx::ValidateApplyRequest(request).Ok());
    }
}

void RejectsBrokenBoundaryContracts() {
    auto request = Request(2);
    request.Monitors[1].ConnectorIndex = 0;
    assert(arcen::iddcx::ValidateApplyRequest(request).Error ==
           arcen::iddcx::ValidationError::DuplicateConnector);

    request = Request(1);
    request.Monitors[0].Edid[10] ^= 1;
    assert(arcen::iddcx::ValidateApplyRequest(request).Error ==
           arcen::iddcx::ValidationError::InvalidEdid);

    request = Request(1);
    request.RenderAdapter = {};
    assert(arcen::iddcx::ValidateApplyRequest(request).Error ==
           arcen::iddcx::ValidationError::InvalidRenderAdapter);
}

void LifecycleRollsBackToPreviousSnapshot() {
    arcen::iddcx::LifecycleModel lifecycle;
    assert(lifecycle.BeginAdapterInitialization());
    lifecycle.FinishAdapterInitialization(true);
    assert(lifecycle.BeginApply(1, 2));
    assert(lifecycle.MarkMonitorPresent(0));
    assert(lifecycle.MarkMonitorPresent(1));
    assert(lifecycle.CommitApply());

    const std::array previous{
        arcen::iddcx::MonitorState::Present,
        arcen::iddcx::MonitorState::Present,
        arcen::iddcx::MonitorState::Absent,
        arcen::iddcx::MonitorState::Absent,
    };
    assert(lifecycle.BeginApply(2, 1));
    lifecycle.FailApplyAndRestore(1, previous);
    assert(lifecycle.ActiveGeneration() == 1);
    assert(lifecycle.ActiveMonitorCount() == 2);

    assert(lifecycle.BeginRemove(1, false));
    assert(lifecycle.MarkMonitorAbsent(0));
    assert(lifecycle.MarkMonitorAbsent(1));
    assert(lifecycle.CommitRemove());
    assert(lifecycle.ActiveGeneration() == 0);
}

void ExhaustedSwapChainsRetireTheMonitor() {
    using arcen::iddcx::DecideSwapChainAssignment;
    using arcen::iddcx::MaxSwapChainAttempts;
    using arcen::iddcx::SwapChainAssignment;
    assert(DecideSwapChainAssignment(0, true) ==
           SwapChainAssignment::Build);
    assert(DecideSwapChainAssignment(MaxSwapChainAttempts - 1, true) ==
           SwapChainAssignment::Build);
    assert(DecideSwapChainAssignment(1, false) ==
           SwapChainAssignment::AbandonForRenderAdapter);
    // Exhausted attempts never report the old failure (a bugcheck); they
    // abandon and retire, whatever the adapter.
    assert(DecideSwapChainAssignment(MaxSwapChainAttempts, true) ==
           SwapChainAssignment::AbandonAndRetire);
    assert(DecideSwapChainAssignment(MaxSwapChainAttempts, false) ==
           SwapChainAssignment::AbandonAndRetire);
}

// Two consecutive departures of one monitor fail: after each it is back on
// its connector with that failure, the change reports it (so nothing
// arrives), and only a successful departure frees the connector.
void AFailedDepartureKeepsItsMonitorThroughEveryRetry() {
    using Slots = std::array<int, ARCEN_IDDCX_MAX_MONITORS>;
    Slots slots{11, 0, 13, 0};
    Slots kept{};
    int refusals = 2;
    const auto detach = [&slots] {
        const Slots taken = slots;
        slots = {};
        return taken;
    };
    const auto depart = [&refusals](const int monitor) {
        if (monitor == 13 && refusals > 0) {
            return -(refusals--);
        }
        return 0;
    };
    const auto succeeded = [](const int status) { return status >= 0; };
    const auto keep = [&slots, &kept](const size_t index, const int monitor,
                                      const int status) {
        assert(slots[index] == 0);
        slots[index] = monitor;
        kept[index] = status;
    };

    assert(arcen::iddcx::DepartDetachedMonitors(detach(), 0, depart,
                                                succeeded, keep) == -2);
    assert((slots == Slots{0, 0, 13, 0}));
    assert(kept[2] == -2);

    assert(arcen::iddcx::DepartDetachedMonitors(detach(), 0, depart,
                                                succeeded, keep) == -1);
    assert((slots == Slots{0, 0, 13, 0}));
    assert(kept[2] == -1);

    assert(arcen::iddcx::DepartDetachedMonitors(detach(), 0, depart,
                                                succeeded, keep) == 0);
    assert((slots == Slots{}));
}

// The driver's apply, REMOVE and handle cleanup, over a portable device: a
// REMOVE keeps its owner until every monitor departed, so a REMOVE whose
// departure the OS refused can be retried by the same handle (neither
// ACCESS_DENIED nor REVISION_MISMATCH), and closing that handle departs the
// monitor too. The final cleanup of a handle releases its ownership even
// when the departure fails, so another handle can apply.
struct RemovableDevice {
    using Slots = std::array<int, ARCEN_IDDCX_MAX_MONITORS>;
    static constexpr int AccessDenied = -100;
    static constexpr int RevisionMismatch = -101;
    static constexpr int DeviceBusy = -102;

    int owner = 0;
    uint32_t activeGeneration = 0;
    Slots slots{};
    int refusals = 0;

    void Apply(const int caller, const uint32_t generation,
               const Slots& monitors) {
        owner = caller;
        activeGeneration = generation;
        slots = monitors;
    }

    // DetachAllLocked: the monitors leave their slots, the owner stays.
    Slots Detach() {
        const Slots taken = slots;
        slots = {};
        activeGeneration = 0;
        return taken;
    }

    int Depart(const Slots& monitors) {
        return arcen::iddcx::DepartDetachedMonitors(
            monitors, 0,
            [this](int) { return refusals > 0 ? -(refusals--) : 0; },
            [](const int status) { return status >= 0; },
            [this](const size_t index, const int monitor, int) {
                slots[index] = monitor;
            });
    }

    int DepartAndRelease(const arcen::iddcx::TopologyEnd end,
                         const int departing, const Slots& detached) {
        return arcen::iddcx::DepartThenRelease<int>(
            end, detached,
            [this](const Slots& monitors) { return Depart(monitors); },
            [](const int status) { return status >= 0; },
            [this, departing] {
                if (owner == departing) {
                    owner = 0;
                }
            });
    }

    int Remove(const int caller, const uint32_t generation) {
        switch (arcen::iddcx::DecideRemove(owner == caller, generation,
                                           activeGeneration)) {
        case arcen::iddcx::RemoveDecision::NotOwner:
            return AccessDenied;
        case arcen::iddcx::RemoveDecision::StaleGeneration:
            return RevisionMismatch;
        case arcen::iddcx::RemoveDecision::Depart:
            break;
        }
        const Slots detached = Detach();
        return DepartAndRelease(arcen::iddcx::TopologyEnd::Withdrawn, caller,
                                detached);
    }

    // ArcenIddCxFileCleanup: DepartAll(state, OwnerClosed, fileObject).
    int CloseHandle(const int caller) {
        if (owner != caller) {
            return 0;
        }
        const int departing = owner;
        const Slots detached = Detach();
        return DepartAndRelease(arcen::iddcx::TopologyEnd::OwnerClosed,
                                departing, detached);
    }

    // ApplyRequest: another handle's topology is DEVICE_BUSY; otherwise
    // every monitor in the slots departs first, and nothing arrives (and
    // nobody takes the topology) unless they all did.
    int ApplyFrom(const int caller, const uint32_t generation,
                  const Slots& monitors) {
        if (owner != 0 && owner != caller) {
            return DeviceBusy;
        }
        const int departure = Depart(Detach());
        if (departure < 0) {
            return departure;
        }
        Apply(caller, generation, monitors);
        return 0;
    }
};

void AFailedRemoveKeepsItsOwnerForTheRetryAndTheHandleClose() {
    using Slots = RemovableDevice::Slots;
    constexpr int handle = 1;
    constexpr int other = 2;

    RemovableDevice retried;
    retried.Apply(handle, 7, Slots{11, 12, 0, 0});
    retried.refusals = 1;
    assert(retried.Remove(handle, 7) == -1);
    assert(retried.owner == handle);
    assert((retried.slots == Slots{11, 0, 0, 0}));
    assert(retried.Remove(other, 7) == RemovableDevice::AccessDenied);
    assert(retried.Remove(handle, 7) == 0);
    assert(retried.owner == 0);
    assert((retried.slots == Slots{}));

    RemovableDevice closed;
    closed.Apply(handle, 7, Slots{11, 0, 0, 0});
    closed.refusals = 1;
    assert(closed.Remove(handle, 7) == -1);
    assert(closed.owner == handle);
    assert(closed.CloseHandle(handle) == 0);
    assert(closed.owner == 0);
    assert((closed.slots == Slots{}));

    // A REMOVE's failure keeps the owner from another handle's apply.
    RemovableDevice held;
    held.Apply(handle, 7, Slots{11, 0, 0, 0});
    held.refusals = 1;
    assert(held.Remove(handle, 7) == -1);
    assert(held.ApplyFrom(other, 8, Slots{21, 0, 0, 0}) ==
           RemovableDevice::DeviceBusy);
    assert((held.slots == Slots{11, 0, 0, 0}));

    // A live topology still refuses a REMOVE for another generation.
    RemovableDevice live;
    live.Apply(handle, 7, Slots{11, 0, 0, 0});
    assert(live.Remove(handle, 6) == RemovableDevice::RevisionMismatch);
    assert(live.owner == handle);
}

// The final cleanup of the owner's handle releases the ownership even when
// the OS refuses the departure, and keeps the undeparted monitor on its
// connector: a new handle's apply is not DEVICE_BUSY, departs that monitor
// first, and arrives nothing until it did.
void AClosedHandleReleasesItsOwnershipWhenItsDepartureFails() {
    using Slots = RemovableDevice::Slots;
    constexpr int closing = 1;
    constexpr int next = 2;

    RemovableDevice device;
    device.Apply(closing, 7, Slots{11, 0, 0, 0});
    device.refusals = 2;
    assert(device.CloseHandle(closing) == -2);
    assert(device.owner == 0);
    assert((device.slots == Slots{11, 0, 0, 0}));

    assert(device.ApplyFrom(next, 8, Slots{21, 0, 0, 0}) == -1);
    assert(device.owner == 0);
    assert((device.slots == Slots{11, 0, 0, 0}));

    assert(device.ApplyFrom(next, 8, Slots{21, 0, 0, 0}) == 0);
    assert(device.owner == next);
    assert(device.activeGeneration == 8);
    assert((device.slots == Slots{21, 0, 0, 0}));

    // A withdrawn topology still keeps its owner over a failed departure.
    assert(!arcen::iddcx::ReleasesOwner(
        arcen::iddcx::TopologyEnd::Withdrawn, false));
    assert(arcen::iddcx::ReleasesOwner(
        arcen::iddcx::TopologyEnd::OwnerClosed, false));
}

}  // namespace

int main() {
    ValidateOneThroughFour();
    RejectsBrokenBoundaryContracts();
    LifecycleRollsBackToPreviousSnapshot();
    ExhaustedSwapChainsRetireTheMonitor();
    AFailedDepartureKeepsItsMonitorThroughEveryRetry();
    AFailedRemoveKeepsItsOwnerForTheRetryAndTheHandleClose();
    AClosedHandleReleasesItsOwnershipWhenItsDepartureFails();
    std::cout << "arcen-iddcx portable contract tests passed\n";
    return 0;
}
