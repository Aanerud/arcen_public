// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! `arcen-pier probe-microphone`: records the Arcen Microphone endpoint as a
//! recording application does and says whether it holds the headless Deck
//! smoke's tone (`arcen_media::audio::tone_check`).
//!
//! Run it in the signed-in user's session while a Deck streams
//! `media-smoke --microphone-tone`: the driver serves only the session its
//! feeder is bound to, so from another session it records silence. It
//! changes no device or default.

#[cfg(windows)]
use arcen_media::audio::tone_check::{ProbeRequest, ToneCheck};

/// Whether an endpoint's adapter is the Arcen microphone driver's device:
/// its device-interface path names the root-enumerated hardware ID the
/// installer creates (`ROOT\ARCENMICROPHONE`, `driver-common.ps1`), which a
/// user cannot rename, unlike the endpoint's friendly name.
fn is_arcen_microphone_adapter(device_id: &str) -> bool {
    device_id
        .to_ascii_lowercase()
        .contains(r"\\?\root#arcenmicrophone#")
}

/// Records, prints the shared result line and returns the exit status: 0
/// heard, 3 silent, 4 other sound, 2 when nothing could be recorded.
#[cfg(windows)]
pub fn run(request: ProbeRequest) -> i32 {
    let mut check: Option<ToneCheck> = None;
    let mut unsupported = None;
    let recorded = crate::audio::record_capture_endpoint(
        &is_arcen_microphone_adapter,
        request.duration(),
        &mut |rate, samples| {
            if check.is_none() && unsupported.is_none() {
                match ToneCheck::new(rate) {
                    Ok(started) => check = Some(started),
                    Err(error) => unsupported = Some(error),
                }
            }
            if let Some(check) = check.as_mut() {
                check.push(samples);
            }
        },
    );
    match (recorded, unsupported) {
        (Err(error), _) => {
            eprintln!("probe-microphone: {error}");
            2
        }
        (Ok(_), Some(error)) => {
            eprintln!("probe-microphone: {error:?}");
            2
        }
        (Ok(endpoint), None) => {
            let report = check.map(|check| check.report()).unwrap_or_default();
            let (line, status) = request.outcome(&endpoint, &report);
            println!("{line}");
            status
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_arcen_microphone_adapter;

    #[test]
    fn only_the_root_enumerated_arcen_adapter_is_the_microphone() {
        assert!(is_arcen_microphone_adapter(
            r"{2}.\\?\ROOT#ARCENMICROPHONE#0000#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\WaveCapture"
        ));
        assert!(is_arcen_microphone_adapter(
            r"\\?\root#arcenmicrophone#0001#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\wave"
        ));
        for other in [
            r"{2}.\\?\USB#VID_046D&PID_0825&MI_02#7&1a2b3c4d&0&0002#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\GLOBAL",
            r"{2}.\\?\ROOT#ARCENMICROPHONEX#0000#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\WaveCapture",
            r"{2}.\\?\HDAUDIO#FUNC_01&VEN_10EC#Arcen Microphone#{6994ad04-93ef-11d0-a3cc-00a0c9223196}",
            "Microphone (Arcen Microphone)",
        ] {
            assert!(!is_arcen_microphone_adapter(other), "{other}");
        }
    }
}
