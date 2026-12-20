// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
use super::*;

/// A `server_hello` whose applied topology serves monitors 1 and 2.
pub(crate) fn hello_with_monitors() -> String {
    use arcen_protocol::messages::{
        AppliedMonitorDescriptorMsg, AppliedMonitorMediaPlanMsg, AppliedMonitorTopologyMsg,
        ClientDisplayId, MultiMonitorCarrierMsg, RotationMsg, ServerHelloMsg,
        ServerMultiMonitorMsg, TopologyBackendKindMsg,
    };
    let monitor = |id: u16, x: i32| AppliedMonitorDescriptorMsg {
        client_display_id: ClientDisplayId::try_from(format!("display-{id}").as_str())
            .expect("display id"),
        session_monitor_id: id,
        x,
        y: 0,
        width_px: 1920,
        height_px: 1080,
        refresh_hz: 60,
        rotation: RotationMsg::Degrees0,
        is_primary: id == 1,
        media_plan: AppliedMonitorMediaPlanMsg {
            stream_epoch: u64::from(id),
            encoder_backend: "videotoolbox".to_owned(),
            encoder_class: "hardware".to_owned(),
            codec: "h265".to_owned(),
            chroma: "yuv420".to_owned(),
            width_px: 1920,
            height_px: 1080,
            fps: 60,
            bitrate_kbps: 18_000,
            cursor_mode: arcen_protocol::messages::CursorMode::Local,
            degraded: false,
            degradation_reason: String::new(),
        },
    };
    let topology = AppliedMonitorTopologyMsg::new(
        1,
        0,
        0,
        3840,
        1080,
        0,
        0,
        MultiMonitorCarrierMsg::MuxedReliableStream,
        vec![monitor(1, 0), monitor(2, 1920)],
    )
    .expect("topology");
    let capability = ServerMultiMonitorMsg::new(
        4,
        vec![RotationMsg::Degrees0],
        true,
        TopologyBackendKindMsg::VirtualOutputs,
        vec![MultiMonitorCarrierMsg::MuxedReliableStream],
        Some(topology),
    )
    .expect("capability");
    let hello: ServerHelloMsg =
        serde_json::from_value(serde_json::json!({"type": "server_hello"})).expect("hello");
    serde_json::to_string(
        &hello
            .with_multi_monitor_v1(&capability)
            .expect("with monitors"),
    )
    .expect("json")
}

#[test]
fn a_hello_names_the_monitors_through_the_shared_helper() {
    use arcen_protocol::share::served_monitors_of_hello_text;
    assert_eq!(
        served_monitors_of_hello_text(&hello_with_monitors()),
        Some(vec![1, 2])
    );
    assert_eq!(
        served_monitors_of_hello_text(r#"{"type":"server_hello"}"#),
        Some(vec![1])
    );
    assert_eq!(served_monitors_of_hello_text("not json"), None);
}

/// The watch reports the shared native state: the first report is the
/// initial one, every lock raises the epoch (a lock undone before the next
/// report is still seen), and nothing is reported until the window server
/// has said.
#[test]
fn the_lock_watch_reports_the_shared_native_state_with_a_lock_epoch() {
    use arcen_session::native_state::NativeStateReport;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let step = Arc::new(AtomicUsize::new(0));
    let reading = Arc::clone(&step);
    // Unlocked, then locked, then unlocked again.
    let watch = crate::screen_lock::LockWatch::start_with(
        move || match reading.fetch_add(1, Ordering::AcqRel) {
            0 | 3.. => Some(false),
            1 | 2 => Some(true),
        },
        Duration::from_millis(20),
    );
    std::thread::sleep(Duration::from_millis(150));
    let first = NativeStateReport::read(&watch.report().expect("known")).expect("a report");
    assert!(first.initial && !first.locked && !first.signed_out);
    assert_eq!(first.lock_epoch, 1, "the lock between the samples was seen");
    let second = NativeStateReport::read(&watch.report().expect("known")).expect("a report");
    assert!(!second.initial);
    assert_eq!(second.lock_epoch, 1);
    // A window server that does not say reports nothing.
    let unknown = crate::screen_lock::LockWatch::start_with(|| None, Duration::from_millis(20));
    assert_eq!(unknown.report(), None);
}

/// A share's own agent write never waits: a busy sink refuses it at once, a
/// failed one is only `false`, a ready one takes it.
#[test]
fn a_share_request_to_the_agent_never_waits_or_fails_the_relay() {
    use futures_util::Sink;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    struct Fake {
        ready: Poll<Result<(), ()>>,
        start: Result<(), ()>,
        taken: usize,
    }
    impl Sink<u8> for Fake {
        type Error = ();
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), ()>> {
            self.ready
        }
        fn start_send(mut self: Pin<&mut Self>, _: u8) -> Result<(), ()> {
            self.taken += 1;
            self.start
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), ()>> {
            Poll::Pending
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), ()>> {
            Poll::Ready(Ok(()))
        }
    }
    let mut busy = Fake {
        ready: Poll::Pending,
        start: Ok(()),
        taken: 0,
    };
    assert!(!try_send_nowait(&mut busy, 1));
    assert_eq!(busy.taken, 0);
    let mut failed = Fake {
        ready: Poll::Ready(Err(())),
        start: Ok(()),
        taken: 0,
    };
    assert!(!try_send_nowait(&mut failed, 1));
    let mut ready = Fake {
        ready: Poll::Ready(Ok(())),
        start: Ok(()),
        taken: 0,
    };
    // Accepted even though the flush is still pending: it goes out with the
    // relay's next write.
    assert!(try_send_nowait(&mut ready, 1));
    assert_eq!(ready.taken, 1);
}

/// A final text is taken only into a write that is then driven to completion
/// with nothing else sent, a second text waits for it, and a failed lane takes
/// nothing more.
#[test]
fn a_share_text_is_taken_only_into_a_write_that_is_driven_to_completion() {
    use futures_util::Sink;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    struct Lane {
        flush: Poll<Result<(), ()>>,
        taken: Vec<String>,
    }
    impl Sink<SessionRecord> for Lane {
        type Error = ();
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), ()>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(mut self: Pin<&mut Self>, item: SessionRecord) -> Result<(), ()> {
            if let SessionRecord::Text(text) = item {
                self.taken.push(text);
            }
            Ok(())
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), ()>> {
            self.flush
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), ()>> {
            Poll::Ready(Ok(()))
        }
    }
    let mut lane = Lane {
        flush: Poll::Pending,
        taken: Vec::new(),
    };
    let mut out = ShareOut::default();
    // The final text is in the one retained write, which is still in flight.
    assert!(out.send(&mut lane, "share_ended"));
    assert!(out.in_flight());
    // Nothing else is written meanwhile: the next text is owed, not lost.
    assert!(!out.send(&mut lane, "share_available"));
    assert_eq!(lane.taken, vec!["share_ended"]);
    // Capacity returns with no other traffic: driving completes the write.
    lane.flush = Poll::Ready(Ok(()));
    assert!(out.drive(&mut lane));
    assert!(!out.in_flight());
    assert!(out.send(&mut lane, "share_available"));
    // A failed flush is not success, and a failed lane takes nothing more.
    lane.flush = Poll::Ready(Err(()));
    assert!(!out.send(&mut lane, "share_stats"));
    assert!(!out.send(&mut lane, "share_stats"));
}
