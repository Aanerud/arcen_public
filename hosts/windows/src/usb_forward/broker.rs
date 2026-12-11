// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The LocalSystem service's half of device forwarding. usbip-win2's
//! controller is administrators-only, so the service runs every `usbip.exe`
//! command the session agent asks for. It does not trust the agent, which
//! runs as the user:
//!
//! - **Before an attach:**
//!   - the endpoint is a loopback listener of the agent's own process;
//!   - the attachment's session is on the console and unlocked;
//!   - the bus ID is well formed;
//!   - the live controller grants only SYSTEM and Administrators;
//!   - the attachment holds fewer than the policy's bound, counted and
//!     taken under one lock.
//! - **While a device is attached:** the service reads the nodes Windows
//!   made of it every 250 ms. A keyboard, mouse, pointer, digitizer,
//!   consumer control, non-HID driver or filter (the shared
//!   `windows_usbip::refuse_nodes`) is detached at once, and the
//!   attachment gets no further device. Leaving the console or locking
//!   detaches every device.
//! - **Hub ports:** read only from `usbip.exe`'s own output, never from
//!   the agent.
//! - **Leases:** the service keeps a lease of every attach, journalled to
//!   an administrators-only file. When the attachment ends, whatever ended
//!   it (a closed Deck, a lost transport, a crashed agent), the service
//!   waits for the commands still running, then detaches every device and
//!   stops the driver's own reconnects (`attach -x`), which otherwise redial
//!   the endpoint for about two hours.
//! - **At service start:** it stops the reconnects of every journalled
//!   lease and detaches every loopback import an earlier run left.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use arcen_observability::usb_forward;
use arcen_usb_bridge::forward_trace::{ForwardRoute as TraceRoute, ForwardSide};
use arcen_usb_bridge::windows_usbip::{
    attach_args, dacl_admin_only, detach_args, loopback_imports, parse_attached_port,
    parse_imported_ports, port_list_args, port_of, refuse_nodes, release_verdict,
    stop_reattach_args, ImportListing,
};
use arcen_usb_bridge::UsbipBusId;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinSet;

use super::{client, nodes, peer, UsbipAction, UsbipReply, UsbipRequest};

/// The most devices one attachment may hold through the service (the
/// shared policy's ceiling).
const MAX_LEASES: usize = arcen_usb_bridge::MAX_HID_FORWARD_DEVICES as usize;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Lease {
    tcp_port: u16,
    busid: UsbipBusId,
    port: Option<u16>,
    /// A device whose detach did not take: retried from this moment on, and
    /// meanwhile still watched and counted.
    retry_at: Option<std::time::Instant>,
}

impl Lease {
    fn new(tcp_port: u16, busid: UsbipBusId, port: Option<u16>) -> Self {
        Self {
            tcp_port,
            busid,
            port,
            retry_at: None,
        }
    }
}

/// How long a device whose detach did not take waits before the next try.
const STUCK_RETRY: std::time::Duration = std::time::Duration::from_secs(10);

/// An attachment's leases. A slot is taken before any check that awaits,
/// so concurrent attaches cannot pass the bound, and none is taken once
/// the attachment has ended or one of its devices was refused.
#[derive(Debug, Default)]
struct Leases {
    held: Vec<Lease>,
    closed: bool,
    refused: Option<String>,
}

impl Leases {
    /// Takes a slot for an attach to `tcp_port`/`busid`.
    fn reserve(&mut self, tcp_port: u16, busid: &UsbipBusId) -> Result<(), String> {
        if self.closed {
            return Err("the attachment has ended".to_owned());
        }
        if let Some(reason) = &self.refused {
            return Err(format!("a device of this attachment was refused: {reason}"));
        }
        if self.held.len() >= MAX_LEASES {
            return Err(format!(
                "this attachment holds {MAX_LEASES} devices already"
            ));
        }
        if self.position(tcp_port, busid).is_some() {
            return Err(format!("127.0.0.1:{tcp_port} is attached already"));
        }
        self.held.push(Lease::new(tcp_port, busid.clone(), None));
        Ok(())
    }

    fn position(&self, tcp_port: u16, busid: &UsbipBusId) -> Option<usize> {
        self.held
            .iter()
            .position(|lease| lease.tcp_port == tcp_port && &lease.busid == busid)
    }

    /// Gives back the lease for `tcp_port`/`busid`.
    fn take(&mut self, tcp_port: u16, busid: &UsbipBusId) -> Option<Lease> {
        self.position(tcp_port, busid)
            .map(|index| self.held.remove(index))
    }

    /// Records the hub port `usbip.exe` named; `false` when the lease was
    /// released meanwhile.
    fn set_port(&mut self, tcp_port: u16, busid: &UsbipBusId, port: u16) -> bool {
        match self.position(tcp_port, busid) {
            Some(index) => {
                self.held[index].port = Some(port);
                true
            }
            None => false,
        }
    }

    /// Ends the attachment: no slot is taken after this; every lease held
    /// is returned for release.
    fn close(&mut self) -> Vec<Lease> {
        self.closed = true;
        std::mem::take(&mut self.held)
    }
}

/// What the service holds an attachment to.
#[derive(Debug, Clone, Copy)]
struct Bounds {
    session_id: u32,
    agent_process_id: u32,
    console_required: bool,
}

/// One attachment's leases and the commands still running for it, shared
/// with the service-wide registry so a stopping service releases them.
#[derive(Default)]
struct Attachment {
    leases: Mutex<Leases>,
    in_flight: std::sync::Mutex<JoinSet<()>>,
    /// Held for a whole release, so a second caller (the stopping service
    /// and the ending relay) returns only when the devices are gone.
    releasing: Mutex<()>,
}

/// Every live attachment, for [`release_everything`] at service stop.
static ATTACHMENTS: std::sync::Mutex<Vec<std::sync::Weak<Attachment>>> =
    std::sync::Mutex::new(Vec::new());

impl Attachment {
    fn spawn(&self, task: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while in_flight.try_join_next().is_some() {}
        in_flight.spawn(task);
    }

    /// Ends the attachment: refuses every later attach, waits for the
    /// commands still running (an attach that completes now is released
    /// too), then detaches every device it holds and stops the driver's
    /// reconnects to its endpoints.
    async fn release_all(&self, reason: &str) {
        let _releasing = self.releasing.lock().await;
        self.leases.lock().await.closed = true;
        let mut running = std::mem::take(
            &mut *self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if !running.is_empty() {
            tracing::info!(
                target: crate::logging::INPUT,
                commands = running.len(),
                %reason,
                "waiting for the service's usbip commands still running before the release"
            );
        }
        while running.join_next().await.is_some() {}
        let held = self.leases.lock().await.close();
        let failed = release_leases(held, reason).await;
        give_back(&self.leases, failed).await;
    }
}

/// Releases `held`; returns the leases whose device did not go.
async fn release_leases(held: Vec<Lease>, reason: &str) -> Vec<Lease> {
    let mut failed = Vec::new();
    for lease in held {
        tracing::info!(
            target: crate::logging::INPUT,
            port = ?lease.port,
            tcp_port = lease.tcp_port,
            %reason,
            "forwarded device released by the service"
        );
        if let Err(error) = release(&lease).await {
            tracing::warn!(target: crate::logging::INPUT, %error, "forwarded device release failed");
            failed.push(lease);
        }
    }
    failed
}

/// Leases whose device did not go: an attachment still running keeps each
/// one (watched, counted toward the bound, retried every
/// [`STUCK_RETRY`]); an ended one hands them to the service-wide retries.
/// Ports are looked up again at each try, never reused.
async fn give_back(leases: &Mutex<Leases>, failed: Vec<Lease>) {
    if failed.is_empty() {
        return;
    }
    let mut kept = Vec::new();
    for mut lease in failed {
        lease.port = listed_port(&lease).await;
        lease.retry_at = Some(std::time::Instant::now() + STUCK_RETRY);
        kept.push(lease);
    }
    let mut state = leases.lock().await;
    if state.closed {
        drop(state);
        for lease in kept {
            stuck::keep(lease);
        }
    } else {
        state.held.extend(kept);
    }
}

/// The hub port `usbip port` lists now for the lease's endpoint and bus ID.
async fn listed_port(lease: &Lease) -> Option<u16> {
    client::run(&port_list_args())
        .await
        .ok()
        .and_then(|output| port_of(&parse_imported_ports(&output), lease.tcp_port, &lease.busid))
}

/// At service stop, before sessions are cancelled: ends every live
/// attachment and releases its devices.
pub(crate) async fn release_everything(reason: &str) {
    let live: Vec<Arc<Attachment>> = ATTACHMENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .collect();
    for attachment in live {
        attachment.release_all(reason).await;
    }
}

/// One attachment's `usbip.exe` commands and leases.
pub(crate) struct UsbipService {
    bounds: Bounds,
    attachment: Arc<Attachment>,
    watching: Arc<AtomicBool>,
    replies_tx: mpsc::UnboundedSender<UsbipReply>,
    replies: mpsc::UnboundedReceiver<UsbipReply>,
}

impl UsbipService {
    /// The service for an attachment whose agent is process
    /// `agent_process_id` in Windows session `session_id`.
    pub(crate) fn new(session_id: u32, agent_process_id: u32) -> Self {
        let (replies_tx, replies) = mpsc::unbounded_channel();
        let attachment = Arc::new(Attachment::default());
        let mut registry = ATTACHMENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.retain(|weak| weak.strong_count() > 0);
        registry.push(Arc::downgrade(&attachment));
        drop(registry);
        Self {
            bounds: Bounds {
                session_id,
                agent_process_id,
                console_required: true,
            },
            attachment,
            watching: Arc::default(),
            replies_tx,
            replies,
        }
    }

    /// Lab only: the lab harness runs outside the console session.
    #[cfg(feature = "usb-forward-lab")]
    pub(crate) fn lab_without_console(mut self) -> Self {
        self.bounds.console_required = false;
        self
    }

    /// Takes the agent's request; the answer comes from [`Self::next_reply`].
    /// Commands run off the relay loop (an attach takes about 70 ms, a
    /// detach about 2 s) and are tracked, so [`Self::release_all`] waits for
    /// them.
    pub(crate) fn request(&self, request: UsbipRequest) {
        let attachment = Arc::clone(&self.attachment);
        let replies = self.replies_tx.clone();
        let bounds = self.bounds;
        self.attachment.spawn(async move {
            let leases = &attachment.leases;
            let result = match request.action {
                UsbipAction::Attach { tcp_port, busid } => {
                    attach(leases, bounds, tcp_port, &busid).await.map(Some)
                }
                UsbipAction::Release { tcp_port, busid } => {
                    release_request(leases, tcp_port, &busid)
                        .await
                        .map(|()| None)
                }
            };
            let _ = replies.send(UsbipReply::new(request.id, result));
        });
    }

    /// The next answer for the agent. Cancel-safe.
    pub(crate) async fn next_reply(&mut self) -> Option<UsbipReply> {
        self.replies.recv().await
    }

    /// Called every [`WATCH_INTERVAL`] by the relay: while a device is
    /// attached, checks the console and the nodes Windows made, off the
    /// relay loop, and detaches what must go.
    pub(crate) fn watch(&self) {
        if self.watching.swap(true, Ordering::AcqRel) {
            return;
        }
        let attachment = Arc::clone(&self.attachment);
        let watching = Arc::clone(&self.watching);
        let bounds = self.bounds;
        self.attachment.spawn(async move {
            watch_leases(&attachment.leases, bounds).await;
            watching.store(false, Ordering::Release);
        });
    }

    /// Ends the attachment (see [`Attachment::release_all`]).
    pub(crate) async fn release_all(&self, reason: &str) {
        self.attachment.release_all(reason).await;
    }
}

/// How often the relay calls [`UsbipService::watch`].
pub(crate) const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

async fn watch_leases(leases: &Mutex<Leases>, bounds: Bounds) {
    let held: Vec<Lease> = leases.lock().await.held.clone();
    if held.is_empty() {
        return;
    }
    if bounds.console_required {
        if let Err(reason) = console_unlocked(bounds.session_id).await {
            let gone = std::mem::take(&mut leases.lock().await.held);
            tracing::info!(
                target: crate::logging::INPUT,
                devices = gone.len(),
                %reason,
                "forwarded devices detached by the service: the session left the console or locked"
            );
            let failed = release_leases(gone, &reason).await;
            give_back(leases, failed).await;
            return;
        }
    }
    // Devices whose detach did not take: retried when due, with the port
    // looked up again.
    let now = std::time::Instant::now();
    for lease in held
        .iter()
        .filter(|lease| lease.retry_at.is_some_and(|at| at <= now))
    {
        let Some(mut retry) = leases.lock().await.take(lease.tcp_port, &lease.busid) else {
            continue;
        };
        retry.port = None;
        if release(&retry).await.is_err() {
            give_back(leases, vec![retry]).await;
        }
    }
    let held: Vec<Lease> = leases.lock().await.held.clone();
    for lease in held {
        let Some(port) = lease.port else { continue };
        #[allow(
            clippy::disallowed_methods,
            reason = "awaited to completion; one bounded configuration-manager, IP-helper or WinVerifyTrust read"
        )]
        let found = tokio::task::spawn_blocking(move || nodes::collect(port))
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
        let Some(reason) = node_refusal(&found) else {
            continue;
        };
        // A refusal ends forwarding for the whole attachment.
        let gone = {
            let mut state = leases.lock().await;
            state.refused = Some(reason.clone());
            std::mem::take(&mut state.held)
        };
        usb_forward::attach_failed(ForwardSide::Pier, TraceRoute::UsbipWin2, None, &reason);
        tracing::warn!(
            target: crate::logging::INPUT,
            port,
            tcp_port = lease.tcp_port,
            devices = gone.len(),
            %reason,
            "the service refused a forwarded device Windows made into something not allowed; \
             every device of this attachment is detached and it gets no further device"
        );
        let failed = release_leases(gone, &reason).await;
        give_back(leases, failed).await;
        return;
    }
}

/// Why the service refuses a device from what reading its nodes gave: the
/// shared refusal, and any failure to read them (fail closed).
fn node_refusal(
    found: &Result<Vec<arcen_usb_bridge::windows_usbip::PnpNode>, String>,
) -> Option<String> {
    match found {
        Ok(nodes) => refuse_nodes(nodes),
        Err(error) => Some(arcen_usb_bridge::windows_usbip::unreadable_nodes(error)),
    }
}

async fn console_unlocked(session_id: u32) -> Result<(), String> {
    #[allow(
        clippy::disallowed_methods,
        reason = "awaited to completion; one bounded configuration-manager, IP-helper or WinVerifyTrust read"
    )]
    tokio::task::spawn_blocking(move || {
        crate::windows_session::session_on_console_unlocked(session_id)
    })
    .await
    .map_err(|error| error.to_string())?
}

async fn attach(
    leases: &Mutex<Leases>,
    bounds: Bounds,
    tcp_port: u16,
    busid: &str,
) -> Result<u16, String> {
    let checked = match UsbipBusId::new(busid) {
        Ok(busid) => {
            // The slot is taken before the checks await, and stays taken
            // while the command runs, so the attachment's end releases it
            // whatever the command did.
            let reserved = leases.lock().await.reserve(tcp_port, &busid);
            match reserved {
                Ok(()) => match check_attach(bounds, tcp_port).await {
                    Ok(()) => Ok(busid),
                    Err(reason) => {
                        leases.lock().await.take(tcp_port, &busid);
                        Err(reason)
                    }
                },
                Err(reason) => Err(reason),
            }
        }
        Err(error) => Err(error.to_string()),
    };
    let busid = match checked {
        Ok(busid) => busid,
        Err(reason) => {
            usb_forward::attach_failed(ForwardSide::Pier, TraceRoute::UsbipWin2, None, &reason);
            return Err(reason);
        }
    };
    if let Err(error) = journal::add(tcp_port, &busid) {
        leases.lock().await.take(tcp_port, &busid);
        let reason = format!("the service could not journal the device's lease: {error}");
        usb_forward::attach_failed(ForwardSide::Pier, TraceRoute::UsbipWin2, None, &reason);
        return Err(reason);
    }
    let outcome = client::run(&attach_args(tcp_port, &busid))
        .await
        .and_then(|output| {
            parse_attached_port(&output)
                .ok_or_else(|| format!("usbip attach named no hub port: {output}"))
        });
    let port = match outcome {
        Ok(port) => port,
        Err(reason) => {
            // Whatever the driver did, it gets no lease and no reconnects.
            let lease = leases
                .lock()
                .await
                .take(tcp_port, &busid)
                .unwrap_or_else(|| Lease::new(tcp_port, busid.clone(), None));
            if release(&lease).await.is_err() {
                give_back(leases, vec![lease]).await;
            }
            return Err(reason);
        }
    };
    if !leases.lock().await.set_port(tcp_port, &busid, port) {
        // Released while the command ran: the import it made goes now.
        let lease = Lease::new(tcp_port, busid, Some(port));
        if release(&lease).await.is_err() {
            give_back(leases, vec![lease]).await;
        }
        return Err("the device was released while it attached".to_owned());
    }
    tracing::info!(
        target: crate::logging::INPUT,
        port,
        tcp_port,
        agent_process_id = bounds.agent_process_id,
        "usbip-win2 attached the agent's loopback endpoint (service, once, never persistent)"
    );
    Ok(port)
}

/// The checks before an attach that read the system.
async fn check_attach(bounds: Bounds, tcp_port: u16) -> Result<(), String> {
    if bounds.console_required {
        console_unlocked(bounds.session_id).await?;
    }
    client::qualify().await.map_err(|error| error.to_string())?;
    controller_admin_only().await?;
    #[allow(
        clippy::disallowed_methods,
        reason = "awaited to completion; one bounded configuration-manager, IP-helper or WinVerifyTrust read"
    )]
    let owner = tokio::task::spawn_blocking(move || peer::listener_owner(tcp_port))
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("nothing listens on 127.0.0.1:{tcp_port}"))?;
    if owner != bounds.agent_process_id {
        return Err(format!(
            "127.0.0.1:{tcp_port} belongs to process {owner}, not this attachment's agent \
             ({})",
            bounds.agent_process_id
        ));
    }
    Ok(())
}

/// Every present usbip-win2 controller's live security grants only SYSTEM
/// and Administrators. A controller still open is restricted and
/// restarted (once per call); the attach is refused until that has taken.
async fn controller_admin_only() -> Result<(), String> {
    let open = open_controllers().await?;
    if open.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    restrict(&open).await;
    let still = open_controllers().await?;
    match still.first() {
        None => {
            // Confirmed now: anything stored while it was open goes.
            purge_stored_attaches().await;
            Ok(())
        }
        Some((id, live)) => Err(format!(
            "usbip-win2's controller {id} lets other accounts attach devices (live {live}); \
             restricting it did not take yet (a restart is pending or failed)"
        )),
    }
}

/// The present controllers whose live security is not administrators-only.
async fn open_controllers() -> Result<Vec<(String, String)>, String> {
    #[allow(
        clippy::disallowed_methods,
        reason = "awaited to completion; one bounded configuration-manager, IP-helper or WinVerifyTrust read"
    )]
    let controllers = tokio::task::spawn_blocking(nodes::controller_security)
        .await
        .map_err(|error| error.to_string())??;
    if controllers.is_empty() {
        return Err("usbip-win2's controller is not present".to_owned());
    }
    Ok(controllers
        .into_iter()
        .filter_map(|controller| match controller.live {
            Ok(live) if dacl_admin_only(&live) => None,
            Ok(live) => Some((controller.id, live)),
            Err(error) => Some((controller.id, format!("unreadable: {error}"))),
        })
        .collect())
}

/// Gives each controller the administrators-only descriptor and restarts
/// it so the descriptor applies. Stored attaches are purged only once the
/// live DACL is confirmed ([`purge_stored_attaches`]): before that, any
/// account could add them back.
#[cfg(windows)]
async fn restrict(open: &[(String, String)]) {
    for (id, was) in open {
        let protected = nodes::protect_controller(id);
        let mut restarted = match &protected {
            Ok(()) => {
                tokio::process::Command::new(crate::system_paths::system32().join("pnputil.exe"))
                    .args(["/restart-device", id])
                    .kill_on_drop(true)
                    .output()
                    .await
                    .map(|output| output.status.success())
                    .unwrap_or(false)
            }
            Err(_) => false,
        };
        if protected.is_ok() && !restarted {
            // After a vetoed restart pnputil refuses the device until a
            // reboot; a polite disable and enable applies it once nothing
            // holds the controller.
            let target = id.clone();
            #[allow(
                clippy::disallowed_methods,
                reason = "awaited to completion; one bounded configuration-manager, IP-helper or WinVerifyTrust read"
            )]
            let cycled =
                tokio::task::spawn_blocking(move || nodes::cycle_controller(&target)).await;
            restarted = matches!(cycled, Ok(Ok(())));
        }
        tracing::warn!(
            target: crate::logging::INPUT,
            controller = %id,
            %was,
            protected = protected.is_ok(),
            restarted,
            "usbip-win2's controller was open to other accounts; restricted to administrators"
        );
    }
}

/// With the controller confirmed administrators-only: removes the
/// persistent attaches usbip-win2 reattaches at driver load (`port
/// --stash`, which Arcen never uses), stops every reconnect, and detaches
/// every loopback import no lease is journalled for. Runs at service start
/// and whenever the service has just restricted an open controller.
async fn purge_stored_attaches() {
    #[cfg(windows)]
    clear_persistent_devices().await;
    let _ = client::run(&["attach".to_owned(), "-X".to_owned()]).await;
    if let Ok(output) = client::run(&port_list_args()).await {
        // Arcen's endpoints are loopback only; imports from other hosts are
        // not Arcen's.
        let leased = journal::read();
        for imported in loopback_imports(&parse_imported_ports(&output)) {
            if leased
                .iter()
                .any(|(tcp_port, busid)| *tcp_port == imported.tcp_port && *busid == imported.busid)
            {
                continue;
            }
            if let Err(error) = client::run(&detach_args(imported.port)).await {
                tracing::info!(target: crate::logging::INPUT, port = imported.port, %error, "usbip detach of an unleased import");
            }
        }
    }
}

/// Removes usbip-win2's stored persistent attaches, wherever the driver
/// keeps them.
#[cfg(windows)]
async fn clear_persistent_devices() {
    for key in [
        r"HKLM\SYSTEM\CurrentControlSet\Services\usbip2_ude\State",
        r"HKLM\SYSTEM\CurrentControlSet\Services\usbip2_ude\Parameters",
    ] {
        let _ = tokio::process::Command::new(crate::system_paths::system32().join("reg.exe"))
            .args(["delete", key, "/v", "PersistentDevices", "/f"])
            .kill_on_drop(true)
            .output()
            .await;
    }
}

async fn release_request(leases: &Mutex<Leases>, tcp_port: u16, busid: &str) -> Result<(), String> {
    let busid = UsbipBusId::new(busid).map_err(|error| error.to_string())?;
    let lease = leases
        .lock()
        .await
        .take(tcp_port, &busid)
        .ok_or_else(|| "no such device on this attachment".to_owned())?;
    let released = release(&lease).await;
    if released.is_err() {
        give_back(leases, vec![lease]).await;
    }
    released
}

/// Detaches the lease's device, stops the driver's reconnects to its
/// endpoint (always, whatever `usbip port` lists), and checks `usbip port`
/// no longer lists it. A lease whose hub port is unknown is found by its
/// endpoint and bus ID; a device listed after the stop is detached again.
/// The lease is retired only when the list was read and no longer names
/// the device (shared `release_verdict`): a list that could not be read is
/// not proof the import is gone (#711 R4-07).
async fn release(lease: &Lease) -> Result<(), String> {
    let listed = || async {
        let output = client::run(&port_list_args()).await;
        if let Err(error) = &output {
            tracing::info!(target: crate::logging::INPUT, %error, "usbip port could not be read");
        }
        ImportListing::read(output.as_deref().ok(), lease.tcp_port, &lease.busid)
    };
    let detach = |port: u16| async move {
        if let Err(error) = client::run(&detach_args(port)).await {
            tracing::info!(target: crate::logging::INPUT, port, %error, "usbip detach (the device may be gone already)");
        }
    };
    let mut listing = match lease.port {
        Some(port) => ImportListing::Present(port),
        None => listed().await,
    };
    let mut stopped = Ok(());
    for _ in 0..2 {
        if let ImportListing::Present(port) = listing {
            detach(port).await;
        }
        stopped = client::run(&stop_reattach_args(lease.tcp_port, &lease.busid))
            .await
            .map(|_| ());
        listing = listed().await;
        if listing == ImportListing::Absent {
            break;
        }
    }
    match release_verdict(stopped, listing) {
        Ok(()) => {
            journal::remove(lease.tcp_port, &lease.busid);
            stuck::forget(lease);
            Ok(())
        }
        Err(reason) => {
            // Kept in the journal; the caller keeps the lease and retries.
            tracing::warn!(target: crate::logging::INPUT, %reason, "the service keeps retrying the release");
            Err(reason)
        }
    }
}

/// Leases whose device did not go after the retries: retried every ten
/// seconds for as long as the service runs, and in the journal for the
/// next start.
mod stuck {
    use super::Lease;

    static HELD: std::sync::Mutex<Vec<Lease>> = std::sync::Mutex::new(Vec::new());
    static RETRYING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    pub(super) fn keep(mut lease: Lease) {
        // Looked up again at each try.
        lease.port = None;
        let mut held = HELD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !held
            .iter()
            .any(|kept| kept.tcp_port == lease.tcp_port && kept.busid == lease.busid)
        {
            held.push(lease);
        }
        drop(held);
        if !RETRYING.swap(true, std::sync::atomic::Ordering::AcqRel) {
            tokio::spawn(async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    let pending = HELD
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    for lease in pending {
                        if super::release(&lease).await.is_ok() {
                            forget(&lease);
                        }
                    }
                }
            });
        }
    }

    pub(super) fn forget(lease: &Lease) {
        HELD.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|kept| !(kept.tcp_port == lease.tcp_port && kept.busid == lease.busid));
    }
}

/// At service start: the reconnects of every journalled lease are stopped,
/// every loopback import an earlier run left is detached and its
/// reconnects stopped, and a controller an upgrade left open is restricted
/// again. Nothing is attached at that moment.
pub(crate) async fn sweep_at_start() {
    if !client::client_path().is_file() {
        return;
    }
    // A journal entry goes only when its device is released (`release`);
    // one that does not go stays, and is retried.
    for (tcp_port, busid) in journal::read() {
        let Ok(busid) = UsbipBusId::new(&busid) else {
            continue;
        };
        let lease = Lease::new(tcp_port, busid, None);
        let result = release(&lease).await;
        if result.is_err() {
            stuck::keep(lease.clone());
        }
        tracing::info!(
            target: crate::logging::INPUT,
            tcp_port,
            ok = result.is_ok(),
            "a journalled forwarded device of an earlier Pier run was released at start"
        );
    }
    if let Ok(output) = client::run(&port_list_args()).await {
        for imported in loopback_imports(&parse_imported_ports(&output)) {
            let Ok(busid) = UsbipBusId::new(&imported.busid) else {
                continue;
            };
            let lease = Lease::new(imported.tcp_port, busid, Some(imported.port));
            let result = release(&lease).await;
            if result.is_err() {
                stuck::keep(lease.clone());
            }
            tracing::info!(
                target: crate::logging::INPUT,
                port = imported.port,
                tcp_port = imported.tcp_port,
                ok = result.is_ok(),
                "a forwarded device left by an earlier Pier run was detached at start"
            );
        }
    }
    // Only once the live DACL is administrators-only: before, any account
    // could store an attach again.
    match controller_admin_only().await {
        Ok(()) => purge_stored_attaches().await,
        Err(reason) => {
            tracing::warn!(target: crate::logging::INPUT, %reason, "usbip-win2's controller is not administrators-only; devices are refused until it is")
        }
    }
}

/// The service's journal of active leases, in an administrators-only file
/// (`%ProgramData%\Arcen\recovery`), so a service that dies with devices
/// attached stops their reconnects at its next start.
mod journal {
    use super::{BTreeSet, Deserialize, Serialize, UsbipBusId};

    const MAX_BYTES: u64 = 64 * 1024;

    #[derive(Debug, Default, Serialize, Deserialize)]
    struct Journal {
        leases: BTreeSet<(u16, String)>,
    }

    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn path() -> std::path::PathBuf {
        crate::paths::recovery_dir().join("usbip-leases.json")
    }

    pub(super) fn read() -> Vec<(u16, String)> {
        std::fs::read_to_string(path())
            .ok()
            .and_then(|text| serde_json::from_str::<Journal>(&text).ok())
            .map(|journal| journal.leases.into_iter().collect())
            .unwrap_or_default()
    }

    fn update(change: impl FnOnce(&mut BTreeSet<(u16, String)>)) -> Result<(), String> {
        let _held = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut journal = std::fs::read_to_string(path())
            .ok()
            .and_then(|text| serde_json::from_str::<Journal>(&text).ok())
            .unwrap_or_default();
        change(&mut journal.leases);
        let written = serde_json::to_vec(&journal)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                crate::recovery::write_atomic_bytes(
                    &path(),
                    &bytes,
                    MAX_BYTES,
                    "usbip lease journal",
                )
            });
        if let Err(error) = &written {
            tracing::warn!(target: crate::logging::INPUT, %error, "usbip lease journal not written");
        }
        written
    }

    /// Journals a lease before its attach runs; an attach that cannot be
    /// journalled does not run.
    pub(super) fn add(tcp_port: u16, busid: &UsbipBusId) -> Result<(), String> {
        update(|leases| {
            leases.insert((tcp_port, busid.as_str().to_owned()));
        })
    }

    pub(super) fn remove(tcp_port: u16, busid: &UsbipBusId) {
        let _ = update(|leases| {
            leases.remove(&(tcp_port, busid.as_str().to_owned()));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn busid(n: u32) -> UsbipBusId {
        UsbipBusId::new(&format!("{n}-{n}")).unwrap()
    }

    /// #711 R4-07: the release reads `usbip port` as present, absent or
    /// unknown, and retires the lease only on the shared verdict. Before,
    /// a failed list read (`.ok()`) counted as the device being gone.
    #[test]
    fn a_release_retires_its_lease_only_on_the_shared_verdict() {
        let source = include_str!("broker.rs");
        let production = &source[..source.find("#[cfg(test)]\nmod tests").expect("tests")];
        let release = production
            .find("async fn release(lease: &Lease)")
            .expect("release");
        let body = &production[release..];
        let body = &body[..body.find("\n}\n").expect("its end")];
        assert!(body.contains("ImportListing::read(output.as_deref().ok()"));
        let verdict = body
            .find("match release_verdict(stopped, listing)")
            .expect("the shared verdict");
        let forget = body
            .find("stuck::forget(lease)")
            .expect("the lease is retired");
        assert!(verdict < forget);
        assert_eq!(body.matches("stuck::forget(").count(), 1);
    }

    #[test]
    fn nodes_that_cannot_be_read_or_are_too_many_are_refused() {
        use arcen_usb_bridge::windows_usbip::{PnpNode, MAX_PNP_NODES};
        assert_eq!(
            node_refusal(&Ok(Vec::new())),
            None,
            "not listed yet is not refused"
        );
        assert!(node_refusal(&Err("CR_FAILURE".to_owned())).is_some());
        let keyboard_behind_vendors: Vec<PnpNode> = (0..=MAX_PNP_NODES)
            .map(|index| PnpNode {
                instance_id: format!("HID\\VID_FFFF&PID_0001&COL{index:02}\\1"),
                inf: Some("input.inf".to_owned()),
                hardware_ids: vec!["HID_DEVICE_UP:FF00_U:0001".to_owned()],
                started: true,
                ..PnpNode::default()
            })
            .collect();
        assert!(node_refusal(&Ok(keyboard_behind_vendors)).is_some());
    }

    #[test]
    fn a_slot_is_taken_before_the_checks_so_the_bound_holds() {
        let mut leases = Leases::default();
        for n in 0..MAX_LEASES {
            let port = u16::try_from(n).unwrap() + 1000;
            leases.reserve(port, &busid(u32::from(port))).unwrap();
        }
        // An attach still being checked holds its slot: the next is refused.
        assert!(leases.reserve(2000, &busid(2000)).is_err());
        // A failed check gives its slot back.
        assert!(leases.take(1000, &busid(1000)).is_some());
        leases.reserve(2000, &busid(2000)).unwrap();
    }

    #[test]
    fn the_same_endpoint_is_not_leased_twice() {
        let mut leases = Leases::default();
        leases.reserve(1000, &busid(7)).unwrap();
        assert!(leases.reserve(1000, &busid(7)).is_err());
        leases.set_port(1000, &busid(7), 3);
        assert_eq!(leases.take(1000, &busid(7)).unwrap().port, Some(3));
    }

    #[test]
    fn an_ended_attachment_takes_no_slot_and_returns_every_lease() {
        let mut leases = Leases::default();
        leases.reserve(1000, &busid(1)).unwrap();
        leases.reserve(1001, &busid(2)).unwrap();
        leases.set_port(1001, &busid(2), 4);
        let held = leases.close();
        assert_eq!(held.len(), 2);
        assert_eq!(
            held[0].port, None,
            "an attach without a port is released too"
        );
        assert!(leases.reserve(1002, &busid(3)).is_err());
        assert!(leases.close().is_empty());
    }
}
