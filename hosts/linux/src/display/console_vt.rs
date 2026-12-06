// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Reads and moves the virtual terminal in front of `seat0`.
//!
//! The adapter for the shared [`arcen_session::foreground_vt`] decision: it
//! reads which terminal is in front, asks the kernel for a free one
//! (`VT_OPENQRY`) and activates one (`VT_ACTIVATE`), waiting a bounded time
//! for the switch instead of blocking in `VT_WAITACTIVE`. The console
//! watch also switches through a spare terminal with it to give GDM its
//! login screen back (shared `console_session::login_screen`, #616).

use std::time::{Duration, Instant};

/// How often a switch is read back while it is awaited.
const SWITCH_POLL: Duration = Duration::from_millis(50);

/// The terminal in front (`/sys/class/tty/tty0/active`, `ttyN`), `None`
/// when the host has no virtual terminals or it cannot be read.
#[must_use]
pub fn foreground() -> Option<u32> {
    std::fs::read_to_string("/sys/class/tty/tty0/active")
        .ok()
        .and_then(|active| parse_active(&active))
}

fn parse_active(active: &str) -> Option<u32> {
    active
        .trim()
        .strip_prefix("tty")?
        .parse()
        .ok()
        .filter(|vt| *vt > 0)
}

/// The first terminal nobody has open (`VT_OPENQRY`), the one an X server
/// started without a `vtN` argument would take.
#[must_use]
pub fn free() -> Option<u32> {
    use std::os::fd::AsRawFd as _;

    // `VT_OPENQRY`.
    nix::ioctl_read_bad!(vt_openqry, 0x5600, nix::libc::c_int);

    let console = open_console()?;
    let mut vt: nix::libc::c_int = -1;
    // SAFETY: `console` is an open terminal for the duration of the call,
    // and `VT_OPENQRY` writes one `int` to the pointer it is given.
    unsafe { vt_openqry(console.as_raw_fd(), &mut vt) }.ok()?;
    u32::try_from(vt).ok().filter(|vt| *vt > 0)
}

/// Activates terminal `vt` and waits up to `wait` for it to be in front.
/// Whether it is in front at the end.
#[must_use]
pub fn activate(vt: u32, wait: Duration) -> bool {
    use std::os::fd::AsRawFd as _;

    // `VT_ACTIVATE`.
    nix::ioctl_write_int_bad!(vt_activate, 0x5606);

    let Ok(number) = nix::libc::c_int::try_from(vt) else {
        return false;
    };
    let Some(console) = open_console() else {
        return false;
    };
    // SAFETY: `console` is an open terminal for the duration of the call;
    // `VT_ACTIVATE` takes the terminal number by value.
    if unsafe { vt_activate(console.as_raw_fd(), number) }.is_err() {
        return false;
    }
    let deadline = Instant::now() + wait;
    loop {
        if foreground() == Some(vt) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(SWITCH_POLL);
    }
}

/// Frees terminal `vt`'s console memory once nobody has it open and it is
/// not in front (`VT_DISALLOCATE`); a terminal in use is kept. Whether it
/// was freed.
pub fn disallocate(vt: u32) -> bool {
    use std::os::fd::AsRawFd as _;

    // `VT_DISALLOCATE`.
    nix::ioctl_write_int_bad!(vt_disallocate, 0x5608);

    let Ok(number) = nix::libc::c_int::try_from(vt) else {
        return false;
    };
    if number == 0 {
        // 0 frees every unused terminal: never asked for.
        return false;
    }
    let Some(console) = open_console() else {
        return false;
    };
    // SAFETY: `console` is an open terminal for the duration of the call;
    // `VT_DISALLOCATE` takes the terminal number by value.
    unsafe { vt_disallocate(console.as_raw_fd(), number) }.is_ok()
}

/// `/dev/tty0`, never as a controlling terminal.
fn open_console() -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(nix::libc::O_NOCTTY | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC)
        .open("/dev/tty0")
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terminal_in_front_is_read_from_sysfs() {
        assert_eq!(parse_active("tty7\n"), Some(7));
        assert_eq!(parse_active("tty1"), Some(1));
        assert_eq!(parse_active("tty0"), None);
        assert_eq!(parse_active("ttyS0"), None);
        assert_eq!(parse_active(""), None);
    }
}
