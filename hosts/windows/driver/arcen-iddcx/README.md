# arcen-iddcx Windows indirect display driver

This directory is original, independently authored Arcen source using only
Microsoft's public UMDF 2, WDF, DXGI/D3D11, and IddCx 1.4 API surface. It does
not copy or derive from Microsoft driver samples, community virtual-display
drivers, third-party source, or proprietary SDK payloads.

The driver exposes one root-enumerated indirect adapter and accepts a fixed
versioned buffered-I/O contract from Arcen Pier. One exclusive control handle
may atomically replace a topology with one through four virtual monitors. Each
monitor carries an exact mode roster, a generated 128-byte EDID, signed desktop
coordinates, rotation, physical-size hints, and a stable connector index. The
driver asks IddCx to bind swapchains to Pier's exact render-adapter LUID and
fails verification when the OS assigns another adapter.

The control handle owns the topology. Explicit rollback departs every monitor;
WDF file cleanup performs the same rollback if Pier crashes or loses the
handle. A failed replacement removes its partial arrivals and recreates the
previous descriptor set. Adapter stop and device cleanup also depart all
monitors. No physical display state or Arcen display-recovery journal is
modified.

The driver drains assigned IddCx swapchains on the exact DXGI render adapter;
Pier remains responsible for independently capturing the resulting Windows
outputs and encoding them. Each drained surface reference is released at once,
and an accepted swapchain belongs to one pump worker, which deletes it when it
stops. A swapchain on the wrong adapter, or one whose bring-up fails, is
abandoned so the OS assigns a fresh one; after three consecutive failures on a
monitor the driver still abandons the swapchain (IddCx bugchecks a driver that
fails the assignment with any other status), marks the binding failed and
departs the monitor from a work item, outside the callback. The device lock is
never held across a wait: a stop or a bring-up that outlasts its five-second
bound retires the worker, which frees itself when it leaves, and every monitor
departure (rollback, replacement, owner cleanup, adapter stop) runs after the
device lock is released, because departing destroys the monitor's swapchain
through the unassign callback, which takes that lock. A separate topology lock,
which no IddCx callback takes, keeps those operations, the retire work item
and the status reads serialized; the retire work item holds it until the
exhausted monitor has departed, so no new monitor arrives on its connector
first. Every departure (replacement, rollback, remove, owner cleanup,
adapter stop, retire) takes one path: a monitor whose departure fails goes
back to its slot with that status, however many times it fails, so the
connector stays taken until a later apply, remove, owner cleanup or adapter
stop departs it, and nothing arrives (neither a new topology nor a rollback
to the previous one) until that departure succeeds. A remove keeps the
handle's ownership until every monitor has departed, so after a failed remove
the same handle may remove again (with its generation or 0) and closing it
departs what is left. Closing the handle always gives up its ownership, even
when that departure fails: the undeparted monitor stays on its connector, and
the next apply, from any handle, departs it first. The two mode callbacks
answer from an immutable copy of the
descriptor in the monitor's own context, never from the reusable connector
slot. The feature is capability-gated and default-off in
`%ProgramData%\Arcen\pier.json`.

Validation without a WDK:

```text
test-driver-portable.cmd
./test-driver-portable.sh
verify-driver-source.ps1
```

Unsigned WDK validation:

```powershell
.\build-driver.ps1 -Configuration Release -Platform x64
```

The exact source manifest rejects missing, changed, or additional files and
forbidden driver/certificate/build payloads. The build script re-verifies that
manifest and forces `SignMode=Off`.

The operator gate is intentionally redundant:

```json
{
  "multi_monitor": {
    "enabled": true
  },
  "platform": {
    "iddcx": {
      "enabled": true,
      "render_adapter": {
        "stable_id": "host-specific-stable-adapter-id"
      }
    }
  }
}
```

Pier withholds the offer unless the exact ABI, complete capability bitmap,
adapter state, idle topology, exact adapter selector, and output enumeration
all verify. The LocalSystem broker opens the protected control device and
passes only that inherited handle to the session agent.

`arcen-iddcx.vcxproj` targets x64 UMDF 2.33 and IddCx 1.4 (Windows 10 1903+).
WDK 10.0.26100 compiles and links Release/x64 with no warnings; INF
signability and catalog generation also pass.
An unsigned WDK build is development evidence only. Do not install, sign,
stage, or deploy this driver without Release/Security-approved certificate and
Microsoft signing inputs. Windows Server distribution remains blocked on an
approved WHQL/HLK path.
