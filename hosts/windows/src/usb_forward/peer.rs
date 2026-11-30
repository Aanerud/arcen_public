// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Who opened a connection to the loopback endpoint: the process that owns
//! the client end of the TCP connection, from the system's connection
//! table. usbip-win2's driver connects from the kernel, so its connection
//! belongs to the System process (the shared `windows_usbip::admit_peer`).

use std::net::SocketAddrV4;

/// The process owning the connection from `client` to `server`, both on
/// loopback; `None` when the table does not list it.
#[cfg(windows)]
pub(crate) fn owner(client: SocketAddrV4, server: SocketAddrV4) -> Option<u32> {
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
        TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows::Win32::Networking::WinSock::AF_INET;

    let mut size = 0_u32;
    let mut buffer: Vec<u64> = Vec::new();
    for _ in 0..4 {
        // SAFETY: the buffer holds `size` bytes (u64-aligned), or none on the
        // first call, which only reports the size.
        let status = unsafe {
            GetExtendedTcpTable(
                (!buffer.is_empty()).then(|| buffer.as_mut_ptr().cast()),
                &mut size,
                false,
                u32::from(AF_INET.0),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER.0 || buffer.is_empty() && status != NO_ERROR.0 {
            buffer = vec![0_u64; (size as usize).div_ceil(8) + 16];
            size = u32::try_from(buffer.len() * 8).ok()?;
            continue;
        }
        if status != NO_ERROR.0 {
            return None;
        }
        // SAFETY: the call filled the buffer with a MIB_TCPTABLE_OWNER_PID
        // whose row count it bounds; rows are read within `size`.
        let table = unsafe { &*buffer.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>() };
        let rows = table.dwNumEntries as usize;
        let room = (size as usize).saturating_sub(std::mem::size_of::<u32>())
            / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        // SAFETY: `table` is the start of the buffer; `rows.min(room)` rows
        // fit in it.
        let rows = unsafe { std::slice::from_raw_parts(table.table.as_ptr(), rows.min(room)) };
        return rows
            .iter()
            .find(|row| {
                endpoint(row.dwLocalAddr, row.dwLocalPort) == client
                    && endpoint(row.dwRemoteAddr, row.dwRemotePort) == server
            })
            .map(|row| row.dwOwningPid);
    }
    None
}

/// A table address and port, both in network byte order.
#[cfg(windows)]
fn endpoint(address: u32, port: u32) -> SocketAddrV4 {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the port is the low 16 bits by definition"
    )]
    let port = u16::from_be(port as u16);
    SocketAddrV4::new(std::net::Ipv4Addr::from(address.to_ne_bytes()), port)
}

#[cfg(not(windows))]
pub(crate) fn owner(_client: SocketAddrV4, _server: SocketAddrV4) -> Option<u32> {
    None
}

/// The process listening on `127.0.0.1:port`, when it is the only socket
/// listening on that port.
#[cfg(windows)]
pub(crate) fn listener_owner(port: u16) -> Option<u32> {
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
        TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows::Win32::Networking::WinSock::AF_INET;

    let wanted = SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, port);
    let mut size = 0_u32;
    let mut buffer: Vec<u64> = Vec::new();
    for _ in 0..4 {
        // SAFETY: as in `owner`.
        let status = unsafe {
            GetExtendedTcpTable(
                (!buffer.is_empty()).then(|| buffer.as_mut_ptr().cast()),
                &mut size,
                false,
                u32::from(AF_INET.0),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER.0 || buffer.is_empty() && status != NO_ERROR.0 {
            buffer = vec![0_u64; (size as usize).div_ceil(8) + 16];
            size = u32::try_from(buffer.len() * 8).ok()?;
            continue;
        }
        if status != NO_ERROR.0 {
            return None;
        }
        // SAFETY: as in `owner`.
        let table = unsafe { &*buffer.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>() };
        let room = (size as usize).saturating_sub(std::mem::size_of::<u32>())
            / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        // SAFETY: as in `owner`.
        let rows = unsafe {
            std::slice::from_raw_parts(
                table.table.as_ptr(),
                (table.dwNumEntries as usize).min(room),
            )
        };
        // Exactly one listener on the port, and it is the loopback one: two
        // sockets sharing a port could hand the import to the other.
        let mut on_port = rows
            .iter()
            .filter(|row| endpoint(row.dwLocalAddr, row.dwLocalPort).port() == port);
        let only = on_port.next()?;
        if on_port.next().is_some() || endpoint(only.dwLocalAddr, only.dwLocalPort) != wanted {
            return None;
        }
        return Some(only.dwOwningPid);
    }
    None
}

#[cfg(not(windows))]
pub(crate) fn listener_owner(_port: u16) -> Option<u32> {
    None
}
