// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Deck-side client for the privileged USB helper.
//!
//! Deck never captures the physical device itself. It connects to the
//! root-owned helper socket, proves the peer is root, and hands the stream to
//! the shared component client (`arcen_deck_core::runtime::usb_component`),
//! which forwards the *same* `arcen-protocol` URB frames the Deck exchanges
//! with the host, so this boundary adds no second wire format. See
//! `docs/adr/0011-macos-privileged-usb-helper.md`.

use arcen_deck_core::runtime::usb_component::{
    open_component_proving, ComponentClient, ComponentProver,
};
use arcen_usb_bridge::component_ipc::{
    encode_frame, read_query_answer, CaptureRequest, ComponentInfo, PROOF_MACH_MESSAGE_ID,
    PROOF_MACH_SERVICE, PROOF_NONCE_BYTES, QUERY_WAIT, TAG_QUERY,
};
use tokio::net::UnixStream;

/// One connected privileged-helper session.
pub type HelperClient = ComponentClient<UnixStream>;

/// How messages name the helper.
const PEER: &str = "privileged USB helper";

/// Default rendezvous path, matching `arcen-usb-helper`'s default and the
/// launchd plist. Every directory on it is root's and writable by nobody
/// else (not `/var/run`, which group `daemon` can write on macOS).
pub const DEFAULT_SOCKET: &str = "/private/var/db/arcen/run/usb-helper.sock";

/// The effective uid of the process at the other end of a Unix socket.
///
/// `getpeereid` reads the credentials the kernel recorded at connect time,
/// never a pid that could be reused.
fn peer_uid(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: both out-params are initialized locals, and the descriptor is
    // borrowed, so it stays open for the duration of the call.
    let result = unsafe { libc::getpeereid(fd.as_raw_fd(), &raw mut uid, &raw mut gid) };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(uid)
}

/// Only root may answer as the privileged helper: anything else listening on
/// the helper's path would receive the host's URB traffic and could feed the
/// Deck a forged device.
fn check_helper_peer(uid: std::io::Result<u32>, path: &str) -> Result<(), String> {
    match uid {
        Ok(0) => Ok(()),
        Ok(uid) => Err(format!(
            "refusing the USB helper at {path}: it runs as uid {uid}, not root; \
             another process may be impersonating the helper"
        )),
        Err(error) => Err(format!(
            "refusing the USB helper at {path}: its credentials cannot be read: {error}"
        )),
    }
}

/// Connects to the helper, proves it runs as root, and asks it for the
/// device `request` names (an older helper is asked the old way for a
/// tablet only).
///
/// # Errors
///
/// Returns a message when the helper is not running, the socket is not
/// reachable by this user, the peer is not root, the helper refused (an
/// `in use:` refusal keeps its prefix), or the handshake frame is
/// malformed.
pub async fn connect(path: &str, request: &CaptureRequest) -> Result<HelperClient, String> {
    let prover: ComponentProver = std::sync::Arc::new(prove_identity);
    open_component_proving(|| verified(path), PEER, request, Some(prover)).await
}

/// Proves this Deck to the helper for `nonce` (#712 R5-09): sends it in a
/// Mach message to the helper's service, whose kernel-written audit trailer
/// tells the helper which signed program sent it. The helper answers on
/// the socket (the hello, or a refusal).
fn prove_identity(nonce: [u8; PROOF_NONCE_BYTES]) -> Result<(), String> {
    use mach2::bootstrap::{bootstrap_look_up, bootstrap_port};
    use mach2::message::{
        mach_msg, mach_msg_header_t, MACH_MSGH_BITS, MACH_MSG_SUCCESS, MACH_MSG_TYPE_COPY_SEND,
        MACH_SEND_MSG, MACH_SEND_TIMEOUT,
    };
    use mach2::port::{mach_port_t, MACH_PORT_NULL};

    #[repr(C)]
    struct Proof {
        header: mach_msg_header_t,
        nonce: [u8; PROOF_NONCE_BYTES],
    }

    let service = std::ffi::CString::new(PROOF_MACH_SERVICE).map_err(|error| error.to_string())?;
    let mut port: mach_port_t = MACH_PORT_NULL;
    // SAFETY: `bootstrap_port` comes from libSystem; `service` is a C string
    // and `port` receives a send right.
    let status = unsafe { bootstrap_look_up(bootstrap_port, service.as_ptr(), &raw mut port) };
    if status != 0 || port == MACH_PORT_NULL {
        return Err(format!(
            "the helper's identity service {PROOF_MACH_SERVICE} is not registered (kern_return {status})"
        ));
    }
    let mut proof = Proof {
        header: mach_msg_header_t {
            msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0),
            msgh_size: u32::try_from(std::mem::size_of::<Proof>()).unwrap_or(u32::MAX),
            msgh_remote_port: port,
            msgh_local_port: MACH_PORT_NULL,
            msgh_voucher_port: MACH_PORT_NULL,
            msgh_id: PROOF_MACH_MESSAGE_ID,
        },
        nonce,
    };
    // SAFETY: `proof` is a fixed-size, initialized, non-complex message whose
    // destination is the send right just looked up.
    let sent = unsafe {
        mach_msg(
            &raw mut proof.header,
            MACH_SEND_MSG | MACH_SEND_TIMEOUT,
            proof.header.msgh_size,
            0,
            MACH_PORT_NULL,
            500,
            MACH_PORT_NULL,
        )
    };
    // SAFETY: `port` is the send right this function owns; COPY_SEND left it.
    unsafe { mach2::mach_port::mach_port_deallocate(mach2::traps::mach_task_self(), port) };
    if sent == MACH_MSG_SUCCESS {
        Ok(())
    } else {
        Err(format!("send the identity proof: mach_msg {sent:#x}"))
    }
}

/// The process id of the other end of a Unix socket (`LOCAL_PEERPID`),
/// only to tell one helper process from the next.
fn peer_pid(fd: std::os::fd::BorrowedFd<'_>) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let mut pid: libc::pid_t = 0;
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::pid_t>()).ok()?;
    // SAFETY: `pid` and `len` are initialized locals sized for the option,
    // and the descriptor is borrowed for the duration of the call.
    let result = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &raw mut len,
        )
    };
    (result == 0).then_some(pid)
}

/// What a helper said to a version query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryAnswer {
    /// Its info; `None` is a helper too old to say.
    pub info: Option<ComponentInfo>,
    /// The helper process that answered, when the system says.
    pub pid: Option<i32>,
}

/// The socket file's identity (device, inode), read without connecting: a
/// helper launchd starts again binds a new socket.
#[must_use]
pub fn socket_identity(path: &str) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Why a version query got no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryFailure {
    /// The socket refuses this user. The bundled helper's socket admits
    /// any user (it checks the console owner itself), so this is a helper
    /// from before that (0.19 handed its socket to whoever owned the
    /// console when it started, the login window at boot): an older one.
    Denied,
    /// No helper answers, or the peer is not root.
    Unreachable(String),
}

/// Asks the helper at `path` which version it is, capturing nothing
/// (`TAG_QUERY`). A helper from before device requests captures its first
/// tablet on any connection, so ask once, not in a loop.
///
/// # Errors
///
/// The socket refuses this user, no helper answers at `path`, or the peer
/// is not root.
pub fn query(path: &str) -> Result<QueryAnswer, QueryFailure> {
    use std::io::Write;
    use std::os::fd::AsFd;
    let mut stream = std::os::unix::net::UnixStream::connect(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            QueryFailure::Denied
        } else {
            QueryFailure::Unreachable(format!("connect privileged USB helper at {path}: {error}"))
        }
    })?;
    check_helper_peer(peer_uid(stream.as_fd()), path).map_err(QueryFailure::Unreachable)?;
    let pid = peer_pid(stream.as_fd());
    stream
        .set_read_timeout(Some(QUERY_WAIT))
        .and_then(|()| stream.set_write_timeout(Some(QUERY_WAIT)))
        .map_err(|error| {
            QueryFailure::Unreachable(format!("set the helper socket's timeouts: {error}"))
        })?;
    let frame = encode_frame(TAG_QUERY, &[])
        .map_err(|error| QueryFailure::Unreachable(error.to_string()))?;
    stream.write_all(&frame).map_err(|error| {
        QueryFailure::Unreachable(format!(
            "ask the privileged USB helper its version: {error}"
        ))
    })?;
    Ok(QueryAnswer {
        info: read_query_answer(&mut stream),
        pid,
    })
}

/// Connects and proves the peer is root.
async fn verified(path: &str) -> Result<UnixStream, String> {
    let stream = UnixStream::connect(path).await.map_err(|error| {
        format!(
            "connect privileged USB helper at {path}: {error}; \
             start it with `sudo arcen-usb-helper`"
        )
    })?;
    {
        use std::os::fd::AsFd;
        if let Err(refusal) = check_helper_peer(peer_uid(stream.as_fd()), path) {
            tracing::error!(target: crate::logging::target::USB, "{refusal}");
            return Err(refusal);
        }
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_socket_matches_the_helpers_launchd_plist() {
        let plist = include_str!("../../../packaging/macos/tech.arcen.deck.usbhelper.plist");
        assert!(
            plist.contains(&format!("<string>{DEFAULT_SOCKET}</string>")),
            "the plist must start the helper on {DEFAULT_SOCKET}"
        );
        assert!(!DEFAULT_SOCKET.starts_with("/var/"));
        assert!(!DEFAULT_SOCKET.starts_with("/private/var/run"));
    }

    #[test]
    fn only_a_root_peer_is_accepted_as_the_helper() {
        assert_eq!(check_helper_peer(Ok(0), DEFAULT_SOCKET), Ok(()));
        let refusal = check_helper_peer(Ok(501), DEFAULT_SOCKET).unwrap_err();
        assert!(refusal.contains("uid 501, not root"), "{refusal}");
        let unreadable = check_helper_peer(
            Err(std::io::Error::from_raw_os_error(libc::ENOTCONN)),
            DEFAULT_SOCKET,
        )
        .unwrap_err();
        assert!(unreadable.contains("cannot be read"), "{unreadable}");
    }

    /// This test process's own uid, as a socket peer sees it.
    fn own_uid() -> u32 {
        use std::os::fd::AsFd;
        let (deck, _impostor) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        peer_uid(deck.as_fd()).expect("peer credentials")
    }

    #[test]
    fn a_helper_peer_that_is_not_root_is_refused() {
        let uid = own_uid();
        if uid != 0 {
            assert!(check_helper_peer(Ok(uid), DEFAULT_SOCKET).is_err());
        }
    }

    #[tokio::test]
    async fn connect_refuses_a_listener_that_is_not_root_before_reading_anything() {
        // A short path: `sun_path` holds 104 bytes.
        let home = std::fs::canonicalize(std::env::var_os("HOME").expect("HOME")).expect("home");
        let directory = home.join(format!(".arcen-hc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir(&directory).expect("scratch directory");
        let path = directory.join("h.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
        // An impostor that would answer with a valid hello.
        let impostor = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = std::io::Write::write_all(
                &mut stream,
                &[1, 0, 0, 0, arcen_usb_bridge::component_ipc::TAG_HELLO],
            );
        });
        let outcome = connect(
            path.to_str().expect("utf-8"),
            &CaptureRequest::tablet(None, None),
        )
        .await;
        let _ = impostor.join();
        let _ = std::fs::remove_dir_all(&directory);
        if own_uid() != 0 {
            let refusal = outcome.expect_err("a non-root helper is refused");
            assert!(refusal.contains("not root"), "{refusal}");
        }
    }
}
