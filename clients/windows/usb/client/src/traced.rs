// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows Deck's forwarding log around its USB component client: every
//! frame between the Pier and the component passes the shared
//! `arcen_observability::usb_forward::UsbForwardLog` once, in order, so the
//! Deck's log lines up with the Pier's record for record.

use arcen_deck_core::runtime::usb::{BoxFuture, UsbSubmitResult, UsbTabletResponder};
use arcen_input::PenEvent;
use arcen_observability::usb_forward::UsbForwardLog;
use arcen_protocol::UsbUrbSubmitHeader;
use arcen_protocol::messages::UsbHardDeviceMsg;
use arcen_usb_bridge::{AttachmentGeneration, UrbId};

/// A responder whose traffic is logged.
pub(crate) struct TracedResponder {
    inner: Box<dyn UsbTabletResponder>,
    forward: UsbForwardLog,
}

impl TracedResponder {
    pub(crate) fn new(inner: Box<dyn UsbTabletResponder>, forward: UsbForwardLog) -> Self {
        Self { inner, forward }
    }
}

impl UsbTabletResponder for TracedResponder {
    fn device(&self) -> UsbHardDeviceMsg {
        self.inner.device()
    }

    fn update_pen(&mut self, event: PenEvent) {
        self.inner.update_pen(event);
    }

    fn submit<'a>(
        &'a mut self,
        header: UsbUrbSubmitHeader,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
        Box::pin(async move {
            self.forward.submit(&header, payload);
            let result = self.inner.submit(header, payload).await;
            match &result {
                Ok(UsbSubmitResult::Immediate(frame)) => self.forward.frame(frame),
                Ok(UsbSubmitResult::Pending) => {}
                Err(reason) => self.forward.failed(reason),
            }
            result
        })
    }

    fn cancel(
        &mut self,
        generation: AttachmentGeneration,
        urb_id: UrbId,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move {
            self.forward.cancel(generation, urb_id);
            let result = self.inner.cancel(generation, urb_id).await;
            match &result {
                Ok(Some(frame)) => self.forward.frame(frame),
                Ok(None) => {}
                Err(reason) => self.forward.failed(reason),
            }
            result
        })
    }

    fn has_async_completions(&self) -> bool {
        self.inner.has_async_completions()
    }

    fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        // Cancel-safe as the inner client is: nothing is logged until its
        // completion is in hand.
        Box::pin(async move {
            let result = self.inner.next_completion().await;
            match &result {
                Ok(frame) => self.forward.frame(frame),
                Err(reason) => self.forward.failed(reason),
            }
            result
        })
    }

    fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
        let Self { inner, forward } = *self;
        forward.detached("the session ended");
        inner.shutdown()
    }

    fn hold(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let held = self.inner.hold().await;
            if held {
                self.forward.detached("held for the next connection");
            }
            held
        })
    }
}
