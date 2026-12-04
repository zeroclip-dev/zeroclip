//! The composition root: the one place that knows both the engine and the
//! Windows adapter crates, and plugs the latter into the former.
//!
//! Each phase adds its adapter here — and adds the crate to the app's
//! `[dependencies]` at the same time:
//!
//! - Phase 1 (done): `video` → `zc_video::GpuVideoSource`
//! - Phase 2 (done): `input` → `zc_input::RawInputSource`; `game_audio` →
//!   `zc_audio::GameAudioSource` (if enabled); `mic` → `zc_audio::MicSource`
//!   (unless the mic is off)
//! - Phase 3: `seek_penalty` → `zc_win::drive::seek_penalty`, the drive probe
//!   that sets DVR dump pacing; `lock_memory` → `zc_win::memory::lock`, which pins the DVR rings
//! - Per-app audio: each enabled app track → `zc_audio::AppAudioSource`, on audio slot
//!   `3 + i` for its index `i` in the app list (disabled entries keep their slot, so toggling
//!   one app never moves another), found by its executable's process tree
//!
//! Ports are built at startup, and audio ports are rebuilt live via [`audio_ports`] whenever
//! audio settings change (game audio, mic, app tracks, compressor, device, or mix gains);
//! push-to-talk ⇄ always-on also flips the gate live.
//!
//! Tests don't come through here: they give the engine synthetic sources instead
//! (`zc_engine::synthetic`).

use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};

use zc_core::media::TrackId;
use zc_core::mix::{MixBus, MixInput, db_to_gain};
use zc_core::ports::{AudioSource, SourceError};
use zc_core::settings::{AppTrack, MicMode, Settings};
use zc_engine::{AudioPorts, Ports};

/// The enabled app tracks with their audio slots. A track's slot is `3 + its index in the list`,
/// enabled or not: toggling one app must not shift the others onto different slots, or a buffer
/// kept across a rebuild would label old audio with the wrong app. `TrackId::audio` rejects a
/// slot past the limit, so a bad index drops the track instead of panicking.
fn app_slots(tracks: &[AppTrack]) -> Vec<(TrackId, &AppTrack)> {
    tracks
        .iter()
        .enumerate()
        .filter(|(_, app)| app.enabled)
        .filter_map(|(i, app)| Some((u8::try_from(3 + i).ok().and_then(TrackId::audio)?, app)))
        .collect()
}

/// Builds the audio sources and shared Master mix bus for the current settings.
///
/// The enabled sources share one Master mix bus: the game is input 0 when it is on, the
/// microphone follows it, and the app tracks come after both.
pub fn audio_ports(settings: &Settings) -> AudioPorts {
    let audio = &settings.audio;
    let mic_on = audio.mic != MicMode::Off;
    let game_input = audio.game_audio.then_some(0);
    let mic_input = mic_on.then(|| usize::from(audio.game_audio));
    let app_base = usize::from(audio.game_audio) + usize::from(mic_on);
    let apps = app_slots(&audio.app_tracks);
    let inputs = app_base + apps.len();
    let bus = (inputs > 0).then(|| {
        let mut bus = MixBus::new(inputs, 2);
        if let Some(input) = game_input {
            bus.set_gain(input, db_to_gain(audio.mix_gain_db.game));
        }
        if let Some(input) = mic_input {
            bus.set_gain(input, db_to_gain(audio.mix_gain_db.mic));
        }
        for input in app_base..inputs {
            bus.set_gain(input, db_to_gain(audio.mix_gain_db.game));
        }
        Arc::new(Mutex::new(bus))
    });
    let mix_for = |input: Option<usize>| {
        input.and_then(|input| bus.as_ref().map(|bus| MixInput::new(Arc::clone(bus), input)))
    };
    // Shared so an app track on the game's own process stays out of the mix (see `AppAudioSource`).
    let game_target = Arc::new(AtomicU32::new(0));
    let app_audio = apps
        .into_iter()
        .enumerate()
        .map(|(i, (track, app))| {
            let resolve = Box::new(|exe: &str| zc_win::process::root_pid_for_exe(exe));
            let source = zc_audio::AppAudioSource::new(track, app.exe.clone(), resolve)
                .with_mix(mix_for(Some(app_base + i)))
                .with_game_target(Arc::clone(&game_target));
            (app.label.clone(), Box::new(source) as Box<dyn AudioSource>)
        })
        .collect();
    AudioPorts {
        game_audio: audio.game_audio.then(|| {
            Box::new(
                zc_audio::GameAudioSource::new()
                    .with_target(Arc::clone(&game_target))
                    .with_mix(mix_for(game_input)),
            ) as Box<dyn AudioSource>
        }),
        mic: mic_on.then(|| {
            Box::new(
                zc_audio::MicSource::new(
                    audio.mic == MicMode::AlwaysOn,
                    audio.mic_compressor,
                    audio.mic_device.clone(),
                )
                .with_mix(mix_for(mic_input)),
            ) as Box<dyn AudioSource>
        }),
        app_audio,
        master_audio: bus
            .map(|bus| Box::new(zc_audio::MasterMix::new(bus)) as Box<dyn AudioSource>),
    }
}

/// Builds all platform adapters for the current settings, including live audio rebuild support.
pub fn ports(settings: &Settings) -> Ports {
    let audio = audio_ports(settings);
    Ports {
        video: Some(Box::new(zc_video::GpuVideoSource::new())),
        input: Some(Box::new(zc_input::RawInputSource::new())),
        game_audio: audio.game_audio,
        mic: audio.mic,
        app_audio: audio.app_audio,
        master_audio: audio.master_audio,
        rebuild_audio: Some(audio_ports),
        seek_penalty: Some(zc_win::drive::seek_penalty),
        lock_memory: Some(pin_memory),
        total_memory: Some(zc_win::memory::total_physical_mib),
    }
}

/// Pins a DVR ring in RAM with `zc_win::memory::lock`. Dropping the guard unpins it.
fn pin_memory(region: &[u8]) -> Result<Box<dyn Send>, SourceError> {
    Ok(Box::new(zc_win::memory::lock(region)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(label: &str, enabled: bool) -> AppTrack {
        AppTrack { label: label.into(), exe: format!("{label}.exe"), enabled }
    }

    #[test]
    fn disabling_an_app_does_not_move_the_others() {
        let slot = |tracks: &[AppTrack], label: &str| {
            app_slots(tracks).into_iter().find(|(_, a)| a.label == label).map(|(t, _)| t)
        };
        let all = [track("A", true), track("B", true), track("C", true)];
        let off = [track("A", false), track("B", true), track("C", true)];
        assert_eq!(slot(&all, "C"), TrackId::audio(5));
        assert_eq!(slot(&off, "C"), slot(&all, "C"));
        assert_eq!(slot(&off, "A"), None);
    }
}
