// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The session window's subclass: every message reaches [`WindowInput`]
//! before the window's own procedure (winit's), which sees only what input
//! did not answer.
//!
//! The procedure is replaced with `SetWindowLongPtrW` and the old one
//! chained with `CallWindowProcW`, so nothing depends on which common
//! controls version the executable's manifest selects (`SetWindowSubclass`
//! is exported by name only from version 6).

use std::cell::RefCell;
use std::rc::Rc;

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GWLP_WNDPROC, GetPropW, GetWindowLongPtrW, RemovePropW,
    SetPropW, SetWindowLongPtrW, WM_NCDESTROY, WNDPROC,
};
use windows::core::{PCWSTR, w};

use super::{WindowInput, hook};

const INPUT_PROP: PCWSTR = w!("ArcenDeckInput");
const PREVIOUS_PROP: PCWSTR = w!("ArcenDeckInputPrevious");

/// `TABLET_DISABLE_PRESSANDHOLD | TABLET_DISABLE_PENTAPFEEDBACK |
/// TABLET_DISABLE_PENBARRELFEEDBACK | TABLET_DISABLE_FLICKS`: the pen draws
/// on the host, so Windows' own pen gestures and feedback stay off here.
const TABLET_PEN_SERVICE_FLAGS: usize = 0x0000_0001 | 0x0000_0008 | 0x0000_0010 | 0x0001_0000;

/// A window's input while it is attached. The window's property holds one
/// strong reference; every message and [`with_input`] call holds another
/// while it runs, so a re-entrant [`detach`] (a nested dispatch destroying
/// the window, or a `with_input` callback) only removes the routing: the
/// input is released and freed when the last running call unwinds.
struct Attached(RefCell<WindowInput>);

impl Drop for Attached {
    fn drop(&mut self) {
        // Exactly once, whether `detach` or the last running call let go.
        let input = self.0.get_mut();
        input.release_all("detach");
        input.close_touchpad();
    }
}

/// A strong reference to the input attached to `hwnd`, if any.
fn attached(hwnd: HWND) -> Option<Rc<Attached>> {
    // SAFETY: reads a property of the caller's window.
    let data = unsafe { GetPropW(hwnd, INPUT_PROP) };
    if data.is_invalid() {
        return None;
    }
    let raw = data.0.cast::<Attached>().cast_const();
    // SAFETY: the property holds a strong reference (`Rc::into_raw` in
    // `attach`) until `detach` removes it, on this thread only; taking
    // another keeps the allocation alive for this call.
    unsafe {
        Rc::increment_strong_count(raw);
        Some(Rc::from_raw(raw))
    }
}

const TABLET_PEN_SERVICE_PROP: PCWSTR = w!("MicrosoftTabletPenServiceProperty");

/// An [`attach`] in progress: owns the input and every property it set
/// until the window procedure is replaced, and undoes them all if it is
/// dropped before [`Setup::commit`].
struct Setup {
    hwnd: HWND,
    cell: *const Attached,
    pen_prop: bool,
    previous_prop: bool,
    input_prop: bool,
}

impl Setup {
    fn set(&self, name: PCWSTR, value: HANDLE) -> windows::core::Result<()> {
        if injected_failure(name) {
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_OUTOFMEMORY,
            ));
        }
        // SAFETY: a property of the caller's window, on this thread.
        unsafe { SetPropW(self.hwnd, name, value) }
    }

    /// The window procedure is replaced: the properties and the input now
    /// belong to the window until [`detach`].
    fn commit(mut self) {
        self.cell = std::ptr::null();
        self.pen_prop = false;
        self.previous_prop = false;
        self.input_prop = false;
    }
}

#[cfg(test)]
fn injected_failure(name: PCWSTR) -> bool {
    // SAFETY: `name` is one of this module's literals.
    let name = unsafe { name.to_string() }.ok();
    tests::FAIL_PROP.with(|fail| fail.get().is_some_and(|fail| name.as_deref() == Some(fail)))
}

#[cfg(not(test))]
fn injected_failure(_name: PCWSTR) -> bool {
    false
}

impl Drop for Setup {
    fn drop(&mut self) {
        // SAFETY: only the properties this setup set, on the caller's
        // window; the cell is the reference `attach` made and nothing else
        // holds it while the procedure is not replaced.
        unsafe {
            if self.input_prop {
                let _ = RemovePropW(self.hwnd, INPUT_PROP);
            }
            if self.previous_prop {
                let _ = RemovePropW(self.hwnd, PREVIOUS_PROP);
            }
            if self.pen_prop {
                let _ = RemovePropW(self.hwnd, TABLET_PEN_SERVICE_PROP);
            }
            if !self.cell.is_null() {
                drop(Rc::from_raw(self.cell));
            }
        }
    }
}

/// Subclasses `hwnd` so `input` sees its messages first. On an error the
/// window is left as it was: its own procedure, none of this module's
/// properties, and the input released.
///
/// # Errors
///
/// When Windows refuses a property or the window procedure, or the window
/// is already subclassed by this module.
pub fn attach(hwnd: HWND, mut input: WindowInput) -> windows::core::Result<()> {
    // SAFETY: reads a property of the caller's window.
    if !unsafe { GetPropW(hwnd, INPUT_PROP) }.is_invalid() {
        return Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_INVALIDARG,
        ));
    }
    // SAFETY: reads the caller's window's procedure.
    let previous = unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) };
    if previous == 0 {
        return Err(windows::core::Error::from_win32());
    }
    input.sync_focus();
    let mut setup = Setup {
        hwnd,
        cell: Rc::into_raw(Rc::new(Attached(RefCell::new(input)))),
        pen_prop: false,
        previous_prop: false,
        input_prop: false,
    };
    // Pen gestures off is best effort; streamed input works without it.
    setup.pen_prop = setup
        .set(
            TABLET_PEN_SERVICE_PROP,
            HANDLE(TABLET_PEN_SERVICE_FLAGS as *mut core::ffi::c_void),
        )
        .is_ok();
    // Everything fallible is in place before the procedure changes, so the
    // new procedure never runs without the one it chains to.
    setup.set(PREVIOUS_PROP, HANDLE(previous as *mut core::ffi::c_void))?;
    setup.previous_prop = true;
    setup.set(INPUT_PROP, HANDLE(setup.cell.cast_mut().cast()))?;
    setup.input_prop = true;
    // SAFETY: the window is the caller's and this thread's; the property's
    // reference lives until the procedure is restored (WM_NCDESTROY or
    // `detach`), which gives it back.
    let replaced = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, proc_address()) };
    if replaced == 0 {
        return Err(windows::core::Error::from_win32());
    }
    if replaced != previous {
        // Another subclass slipped in between: put it back, chain nothing
        // stale.
        // SAFETY: restores the procedure this call just replaced.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, replaced) };
        return Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_UNEXPECTED,
        ));
    }
    setup.commit();
    Ok(())
}

/// Restores the window's own procedure and lets go of its input (the
/// session window goes away before `WM_NCDESTROY`). The input releases what
/// it holds on the host and is freed now, or, when this runs inside one of
/// its own calls, once that call unwinds.
pub fn detach(hwnd: HWND) {
    // SAFETY: the properties `attach` set; the data is its strong reference.
    unsafe {
        let data = RemovePropW(hwnd, INPUT_PROP).unwrap_or_default();
        let previous = RemovePropW(hwnd, PREVIOUS_PROP).unwrap_or_default();
        if !previous.is_invalid() && GetWindowLongPtrW(hwnd, GWLP_WNDPROC) == proc_address() {
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, previous.0 as isize);
        }
        if !data.is_invalid() {
            drop(Rc::from_raw(data.0.cast::<Attached>().cast_const()));
        }
    }
    hook::uninstall(hwnd);
}

/// Runs `apply` on the window's input (the shell's calls: a session began,
/// the image moved, the menu toggled the grab). `None` when the window has
/// no input attached or it is busy with a message.
pub fn with_input<T>(hwnd: HWND, apply: impl FnOnce(&mut WindowInput) -> T) -> Option<T> {
    let attached = attached(hwnd)?;
    let mut input = attached.0.try_borrow_mut().ok()?;
    Some(apply(&mut input))
}

fn proc_address() -> isize {
    (subclass_proc as *const () as usize).cast_signed()
}

fn previous_proc(hwnd: HWND) -> WNDPROC {
    // SAFETY: the window procedure `attach` replaced, stored as a property.
    unsafe {
        let previous = GetPropW(hwnd, PREVIOUS_PROP);
        if previous.is_invalid() {
            return None;
        }
        std::mem::transmute::<*mut core::ffi::c_void, WNDPROC>(previous.0)
    }
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let previous = previous_proc(hwnd);
    let chain = |hwnd, msg, wparam, lparam| {
        // SAFETY: passes the message to the window's own procedure.
        unsafe {
            if previous.is_some() {
                CallWindowProcW(previous, hwnd, msg, wparam, lparam)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
    };
    if msg == WM_NCDESTROY {
        detach(hwnd);
        return chain(hwnd, msg, wparam, lparam);
    }
    if let Some(attached) = attached(hwnd) {
        // A message sent while input is already handling one (a nested
        // PeekMessage dispatching a sent message) goes straight on.
        let handled = match attached.0.try_borrow_mut() {
            Ok(mut input) => input.handle(msg, wparam, lparam),
            Err(_) => None,
        };
        if let Some(result) = handled {
            return result;
        }
    }
    chain(hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, GWLP_WNDPROC, GetPropW, GetWindowLongPtrW, WM_KEYDOWN,
    };

    use super::super::InputEvent;
    use super::super::modal_tests::{Sent, session_input};
    use super::{
        INPUT_PROP, PREVIOUS_PROP, TABLET_PEN_SERVICE_PROP, attach, detach, proc_address,
        with_input,
    };

    thread_local! {
        /// The property whose `SetPropW` an `attach` on this thread fails.
        pub(super) static FAIL_PROP: Cell<Option<&'static str>> = const { Cell::new(None) };
    }

    /// Return's host key code (`arcen_protocol::keys::KEY_RETURN`).
    const KEY_RETURN: u32 = 0x0100_0004;

    /// The host key edges for Return the sink got since the last call.
    fn return_edges(sent: &Sent) -> Vec<bool> {
        sent.take()
            .into_iter()
            .filter_map(|event| match event {
                InputEvent::Keys(edges) => Some(edges),
                _ => None,
            })
            .flatten()
            .filter(|edge| edge.qt_key == KEY_RETURN)
            .map(|edge| edge.pressed)
            .collect()
    }

    /// The window's input holding Return on the host.
    fn holding_return() -> (super::super::modal_tests::TestWindow, Sent) {
        let (window, input, sent) = session_input();
        attach(window.0, input).expect("attached");
        let pressed = with_input(window.0, |input| {
            input.handle(WM_KEYDOWN, WPARAM(0x0D), LPARAM(0x001C_0001))
        });
        assert!(pressed.is_some_and(|handled| handled.is_some()));
        assert_eq!(return_edges(&sent), vec![true]);
        (window, sent)
    }

    #[test]
    fn a_detach_inside_its_own_call_releases_once_the_call_unwinds() {
        let (window, sent) = holding_return();
        let released_inside = with_input(window.0, |_input| {
            detach(window.0);
            // Still alive and borrowed here; nothing released yet.
            return_edges(&sent)
        });
        assert_eq!(released_inside, Some(vec![]));
        assert_eq!(
            return_edges(&sent),
            vec![false],
            "released once, after the call"
        );
        assert!(with_input(window.0, |_| ()).is_none(), "routing removed");
        detach(window.0);
        assert_eq!(return_edges(&sent), Vec::<bool>::new(), "never twice");
    }

    #[test]
    fn the_window_destroyed_inside_a_call_releases_once_the_call_unwinds() {
        let (window, sent) = holding_return();
        with_input(window.0, |_input| {
            // SAFETY: the test's window, on this thread; WM_NCDESTROY
            // reaches the subclass while this call holds the input.
            let _ = unsafe { DestroyWindow(window.0) };
        });
        assert_eq!(return_edges(&sent), vec![false]);
        drop(window);
        assert_eq!(return_edges(&sent), Vec::<bool>::new());
    }

    #[test]
    fn a_plain_detach_releases_at_once() {
        let (window, sent) = holding_return();
        detach(window.0);
        assert_eq!(return_edges(&sent), vec![false]);
        drop(window);
        assert_eq!(return_edges(&sent), Vec::<bool>::new());
    }

    #[test]
    fn a_failed_attach_leaves_the_window_as_it_was() {
        for failing in ["ArcenDeckInputPrevious", "ArcenDeckInput"] {
            let (window, input, _sent) = session_input();
            // SAFETY: reads the test window's procedure.
            let own = unsafe { GetWindowLongPtrW(window.0, GWLP_WNDPROC) };
            FAIL_PROP.with(|fail| fail.set(Some(failing)));
            let result = attach(window.0, input);
            FAIL_PROP.with(|fail| fail.set(None));
            assert!(result.is_err(), "{failing}");
            // SAFETY: reads the test window's procedure and properties.
            unsafe {
                assert_eq!(GetWindowLongPtrW(window.0, GWLP_WNDPROC), own, "{failing}");
                assert_ne!(own, proc_address());
                for prop in [INPUT_PROP, PREVIOUS_PROP, TABLET_PEN_SERVICE_PROP] {
                    assert!(GetPropW(window.0, prop).is_invalid(), "{failing}");
                }
            }
            assert!(with_input(window.0, |_| ()).is_none(), "{failing}");
        }
    }
}
