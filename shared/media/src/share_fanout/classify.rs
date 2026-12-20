// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The record classifier of a share's tap (ADR 0037): what an operator-lane
//! binary record is, whether a viewer can start at it, and which session
//! monitor it belongs to. One function, used by every Pier, so no Pier has a
//! classifier of its own to drift.

use arcen_protocol::canvas::{CANVAS_PREFIX_BYTES, CANVAS_RECORD_VERSION, CanvasRecordKind};
use arcen_protocol::cursor_position::decode_cursor_position;
use arcen_protocol::share::share_monitor_id;
use arcen_protocol::wire::{FrameType, decode_video_header};

use super::ShareRecordKind;

/// What [`classify_record`] says of one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareRecordClass {
    pub kind: ShareRecordKind,
    /// Whether a viewer can start here: a video key frame, a canvas reset.
    pub key_frame: bool,
    /// The session monitor the record belongs to ([`share_monitor_id`]: a
    /// single stream is monitor 1), or `None` for a record of the whole
    /// session (audio, the cursor image), which goes to every share.
    pub session_monitor_id: Option<u16>,
}

impl ShareRecordClass {
    /// Whether a share of `session_monitor_id` carries the record.
    #[must_use]
    pub fn belongs_to(&self, session_monitor_id: u16) -> bool {
        self.session_monitor_id
            .is_none_or(|monitor| monitor == session_monitor_id)
    }
}

/// Classifies one binary record of the operator's lanes exactly as the lane
/// routing does (`LaneRole::for_frame_type`): the records of the video,
/// refinement, audio-output and input/cursor lanes. `None` for a record a
/// share does not carry (clipboard, USB, HID, microphone) and for a record
/// whose header is not valid.
///
/// Canvas operations and refinement exist only for the primary display (a
/// single stream), so they classify as session monitor 1 unless a canvas
/// record names another.
#[must_use]
pub fn classify_record(bytes: &[u8]) -> Option<ShareRecordClass> {
    let frame = FrameType::try_from(*bytes.first()?).ok()?;
    let (kind, key_frame, monitor) = match frame {
        FrameType::Audio => (ShareRecordKind::Audio, false, None),
        FrameType::CursorUpdate => (ShareRecordKind::CursorImage, false, None),
        FrameType::CursorPosition => {
            let position = decode_cursor_position(bytes).ok()?;
            (
                ShareRecordKind::Pointer,
                false,
                Some(share_monitor_id(position.monitor_id)),
            )
        }
        FrameType::Canvas => {
            if bytes.len() < CANVAS_PREFIX_BYTES || bytes[1] != CANVAS_RECORD_VERSION {
                return None;
            }
            let kind = CanvasRecordKind::from_wire(bytes[2])?;
            // Canvas exists only for the primary display (a single stream):
            // a record naming another monitor is not this contract's.
            let monitor = share_monitor_id(u16::from_be_bytes([bytes[4], bytes[5]]));
            if monitor != share_monitor_id(0) {
                return None;
            }
            (
                ShareRecordKind::Canvas,
                kind == CanvasRecordKind::Reset,
                Some(monitor),
            )
        }
        FrameType::RefineFence
        | FrameType::RefineBarrier
        | FrameType::RefineTiles
        | FrameType::RefineDigest => (
            ShareRecordKind::Refinement,
            false,
            Some(share_monitor_id(0)),
        ),
        video if video.is_legacy_video() || video.is_region_video() => {
            let header = decode_video_header(bytes).ok()?;
            (
                ShareRecordKind::Video,
                header.is_keyframe(),
                Some(share_monitor_id(header.monitor_id)),
            )
        }
        _ => return None,
    };
    Some(ShareRecordClass {
        kind,
        key_frame,
        session_monitor_id: monitor,
    })
}

#[cfg(test)]
mod tests {
    use arcen_protocol::cursor_position::{CursorPosition, encode_cursor_position};
    use arcen_protocol::lanes::{LaneRole, lane_for_binary_message};
    use arcen_protocol::wire::{
        ChromaSubsampling, VIDEO_KEYFRAME_FLAG, VideoCodec, VideoHeader, encode_audio_header,
        encode_video_header,
    };

    use super::*;

    fn video(frame_type: FrameType, flags: u8, monitor_id: u16) -> Vec<u8> {
        let region = frame_type.is_region_video();
        let mut bytes = encode_video_header(VideoHeader {
            frame_type,
            codec: VideoCodec::H265,
            chroma: ChromaSubsampling::Yuv420,
            flags,
            timestamp_ms: 7,
            monitor_id,
            topology_generation: u64::from(region),
            stream_epoch: u64::from(region),
        });
        bytes.extend_from_slice(&[0, 0, 0, 1, 0x40]);
        bytes
    }

    fn class(bytes: &[u8]) -> ShareRecordClass {
        classify_record(bytes).expect("a shared record")
    }

    #[test]
    fn video_headers_give_the_key_flag_and_the_monitor() {
        let delta = class(&video(FrameType::RegionVideoH265, 0, 3));
        assert_eq!(
            delta,
            ShareRecordClass {
                kind: ShareRecordKind::Video,
                key_frame: false,
                session_monitor_id: Some(3)
            }
        );
        let key = class(&video(FrameType::RegionVideoH265, VIDEO_KEYFRAME_FLAG, 3));
        assert!(key.key_frame);
        // A full-frame type is a key frame by its type; a single stream's 0 is monitor 1.
        let legacy = class(&video(FrameType::VideoH265, VIDEO_KEYFRAME_FLAG, 0));
        assert!(legacy.key_frame);
        assert_eq!(legacy.session_monitor_id, Some(1));
        assert!(class(&video(FrameType::RegionVideoFull, 0, 2)).key_frame);
    }

    #[test]
    fn a_truncated_or_unknown_record_is_not_classified() {
        assert_eq!(classify_record(&[]), None);
        assert_eq!(classify_record(&[0xEE, 1, 2]), None);
        let header = video(FrameType::RegionVideoH265, 0, 1);
        assert_eq!(classify_record(&header[..10]), None);
        assert_eq!(classify_record(&[FrameType::Canvas as u8, 1, 1]), None);
        assert_eq!(classify_record(&[FrameType::CursorPosition as u8; 8]), None);
    }

    #[test]
    fn the_cursor_image_and_the_cursor_position_are_apart() {
        let update = arcen_protocol::cursor::CursorUpdate {
            sequence: 1,
            output: 0,
            generation: 1,
            fallback: arcen_protocol::messages::CursorShapeKind::Default,
            appearance: arcen_protocol::cursor::CursorAppearance::Hidden,
        };
        let image = class(&arcen_protocol::cursor::encode_cursor_update(&update).unwrap());
        assert_eq!(image.kind, ShareRecordKind::CursorImage);
        assert_eq!(image.session_monitor_id, None);
        let position = |monitor_id| {
            encode_cursor_position(&CursorPosition {
                sequence: 1,
                on_stream: true,
                output: 0,
                generation: 1,
                monitor_id,
                x: 10,
                y: 20,
                space_width: 1920,
                space_height: 1080,
            })
            .unwrap()
        };
        let pointer = class(&position(2));
        assert_eq!(pointer.kind, ShareRecordKind::Pointer);
        assert_eq!(pointer.session_monitor_id, Some(2));
        assert_eq!(class(&position(0)).session_monitor_id, Some(1));
    }

    #[test]
    fn audio_goes_to_every_share() {
        let audio = encode_audio_header(arcen_protocol::wire::AudioHeader {
            codec: arcen_protocol::wire::AudioCodec::Opus,
            timestamp_ms: 5,
        });
        let class = class(&audio);
        assert_eq!(class.kind, ShareRecordKind::Audio);
        assert!(class.belongs_to(1) && class.belongs_to(9));
    }

    #[test]
    fn canvas_resets_are_the_places_a_viewer_can_start() {
        let record = |kind: u8, monitor: u16| {
            let mut bytes = vec![0u8; CANVAS_PREFIX_BYTES + 12];
            bytes[0] = FrameType::Canvas as u8;
            bytes[1] = CANVAS_RECORD_VERSION;
            bytes[2] = kind;
            bytes[4..6].copy_from_slice(&monitor.to_be_bytes());
            bytes
        };
        let reset = class(&record(CanvasRecordKind::Reset.wire(), 0));
        assert_eq!(reset.kind, ShareRecordKind::Canvas);
        assert!(reset.key_frame);
        assert_eq!(reset.session_monitor_id, Some(1));
        let frame = class(&record(CanvasRecordKind::Frame.wire(), 1));
        assert!(!frame.key_frame);
        assert_eq!(frame.session_monitor_id, Some(1));
        // Another monitor's canvas bytes are not remapped to the primary.
        assert_eq!(
            classify_record(&record(CanvasRecordKind::Frame.wire(), 4)),
            None
        );
        assert_eq!(classify_record(&record(9, 1)), None);
        let mut other_version = record(1, 1);
        other_version[1] = 9;
        assert_eq!(classify_record(&other_version), None);
    }

    #[test]
    fn refinement_belongs_to_the_single_stream() {
        for frame in [
            FrameType::RefineFence,
            FrameType::RefineBarrier,
            FrameType::RefineTiles,
            FrameType::RefineDigest,
        ] {
            let class = class(&[frame as u8, 1, 0, 0]);
            assert_eq!(class.kind, ShareRecordKind::Refinement);
            assert!(!class.key_frame);
            assert!(class.belongs_to(1) && !class.belongs_to(2));
        }
    }

    #[test]
    fn it_agrees_with_the_lane_routing_on_what_a_share_carries() {
        for byte in 0..=u8::MAX {
            let Some(lane) = lane_for_binary_message(&[byte]) else {
                continue;
            };
            let shared = matches!(
                lane,
                LaneRole::Video | LaneRole::Refine | LaneRole::AudioOutput | LaneRole::InputCursor
            );
            // A one-byte record has no valid header, so only the lanes a share
            // never carries are checked as absent; the rest are checked by the
            // header tests above.
            if !shared {
                assert_eq!(classify_record(&[byte, 1, 0, 0]), None, "{byte:#x}");
            }
        }
    }

    #[test]
    fn a_share_of_one_monitor_takes_only_its_records() {
        let other = class(&video(FrameType::RegionVideoH265, 0, 2));
        assert!(other.belongs_to(2) && !other.belongs_to(1));
    }
}
