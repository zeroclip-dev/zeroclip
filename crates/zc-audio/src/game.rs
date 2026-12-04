use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use windows::Win32::Media::Audio::{
    IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use zc_core::Hns;
use zc_core::media::TrackId;
use zc_core::mix::MixInput;
use zc_core::ports::{AudioSource, AudioStart, Emit, SourceError};
use zc_core::sink::SharedSink;
use zc_core::watchdog::HealthEvent;
use zc_win::error::WinResultExt;

use crate::capture::{Mmcss, Stream, Worker, pcm16_format};
use crate::loopback::{self, PidRetry};
use crate::notify::DefaultDeviceWatcher;

/// Track 1: the focused game's audio via WASAPI *process loopback*, include mode:
/// only the target process and its children are captured, so Discord, music
/// and notifications stay out.
///
/// Activation goes through `ActivateAudioInterfaceAsync` with
/// [`AUDIOCLIENT_ACTIVATION_PARAMS`](https://learn.microsoft.com/windows/win32/api/audioclientactivationparams/ns-audioclientactivationparams-audioclient_activation_params)
/// (see Microsoft's ApplicationLoopback sample). Needs Windows 11 (build 20348+).
/// Retargeting is live: the capture thread notices a new pid within 100 ms. The track has
/// no holes: while the game is quiet, or nothing is targeted, the thread writes silence,
/// so the track runs from the moment capture starts.
#[derive(Debug, Default)]
pub struct GameAudioSource {
    /// The target pid; 0 means none (pid 0 is the Idle process, never a game).
    target: Arc<AtomicU32>,
    /// This source's input in the Master mix, if it has one.
    mix: Option<MixInput>,
    worker: Option<Worker>,
}

impl GameAudioSource {
    /// A stopped source with no target yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Puts this source in the Master mix as `mix`. Set it before `start`. `None` keeps the
    /// source out of the mix.
    #[must_use]
    pub fn with_mix(mut self, mix: Option<MixInput>) -> Self {
        self.mix = mix;
        self
    }

    /// Shares `target` as this source's target pid, so app tracks can see which process the game
    /// track already captures. Set it before `start`.
    #[must_use]
    pub fn with_target(mut self, target: Arc<AtomicU32>) -> Self {
        self.target = target;
        self
    }

    /// The process tree being captured.
    #[must_use]
    pub fn target_pid(&self) -> Option<u32> {
        Some(self.target.load(Ordering::Relaxed)).filter(|&p| p != 0)
    }
}

/// Whole-system loopback of the default playback device: the fallback before
/// Windows 11 build 20348. It records everything, Discord included, and
/// delivers nothing while nothing plays; the capture loop pads those gaps with
/// silence (`Encode::pad_silence`).
fn open_endpoint_loopback(
    format: &windows::Win32::Media::Audio::WAVEFORMATEX,
) -> Result<Stream, SourceError> {
    // SAFETY: plain COM calls on this thread's apartment.
    let client: IAudioClient = unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("MMDeviceEnumerator")?;
        let device = devices
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("default playback device")?;
        device.Activate(CLSCTX_ALL, None).context("IMMDevice::Activate")?
    };
    Stream::start(client, true, format)
}

impl AudioSource for GameAudioSource {
    fn track(&self) -> TrackId {
        TrackId::GameAudio
    }

    fn start(
        &mut self,
        config: &AudioStart,
        sink: SharedSink,
        _health: Emit<HealthEvent>,
    ) -> Result<(), SourceError> {
        self.stop();
        let (config, target, mix) = (*config, Arc::clone(&self.target), self.mix.clone());
        self.worker = Some(Worker::spawn("zc-game-audio", move |stop, ready| {
            let (_apartment, _mf, mut encode) =
                match loopback::setup(TrackId::GameAudio, &config, mix) {
                    Ok(parts) => {
                        ready(Ok(()));
                        parts
                    }
                    Err(e) => return ready(Err(e)),
                };
            let _mmcss = Mmcss::join();
            let format = pcm16_format(config.sample_rate, config.channels);
            let (mut current, mut stream) = (0u32, None::<Stream>);
            // Set once process loopback turns out to be unsupported (pre-20348).
            let mut endpoint = false;
            let mut default_watcher = None::<DefaultDeviceWatcher>;
            // Per-PID retry backoff so switching to a new target PID retries immediately.
            let mut pid_retry = PidRetry::new(Hns::from_secs(1));
            // Endpoint-fallback retry pacing.
            let mut endpoint_retry_at = Hns::ZERO;
            while !stop.load(Ordering::Acquire) {
                let want = target.load(Ordering::Relaxed);
                if endpoint {
                    if default_watcher.is_none() {
                        default_watcher = DefaultDeviceWatcher::new(eRender)
                            .inspect_err(|e| {
                                tracing::debug!(%e, "couldn't watch default playback changes");
                            })
                            .ok();
                    }
                    if default_watcher.as_ref().is_some_and(DefaultDeviceWatcher::take_changed)
                        && stream.is_some()
                    {
                        tracing::info!("default playback device changed; reopening loopback");
                        stream = None;
                        endpoint_retry_at = Hns::ZERO;
                    }
                    // Targets don't matter any more; (re)open after a device change.
                    let now = zc_win::clock::now();
                    if stream.is_none() && now >= endpoint_retry_at {
                        stream = open_endpoint_loopback(&format)
                            .inspect_err(|e| tracing::debug!(%e, "playback device unavailable"))
                            .ok();
                        if stream.is_some()
                            && let Some(watcher) = &default_watcher
                        {
                            let _ = watcher.take_changed();
                        }
                        endpoint_retry_at = now + Hns::from_secs(1);
                    }
                } else if want != current {
                    // A retarget leaves a gap, which the silence below fills.
                    stream = None;
                    // `current` is the pid only once its stream runs; a failure leaves it at 0
                    // so `pid_retry` backs off for the same PID while letting a new PID try
                    // immediately.
                    current = 0;
                    if pid_retry.should_try(want, zc_win::clock::now()) {
                        match loopback::activate(want).and_then(|c| Stream::start(c, true, &format))
                        {
                            Ok(s) => {
                                tracing::info!(pid = want, "capturing game audio");
                                stream = Some(s);
                                current = want;
                                pid_retry.record_success();
                            }
                            Err(SourceError::Unsupported(e)) => {
                                tracing::info!(%e, "falling back to whole-system loopback");
                                endpoint = true;
                            }
                            Err(e) => {
                                tracing::warn!(pid = want, %e, "can't capture this process's audio");
                                pid_retry.record_failure(want, zc_win::clock::now());
                            }
                        }
                    }
                }
                // Before any read: silence up to 100 ms ago, so a buffer after a gap (no target,
                // a retarget, a failed activation, the playback device away) lands after it.
                if let Err(e) = encode.pad_silence(zc_win::clock::now(), &*sink) {
                    tracing::warn!(%e, "game audio silence failed");
                }
                match &stream {
                    Some(s) => {
                        if let Err(e) =
                            s.read(|pcm, frames, qpc| encode.push(pcm, frames, qpc, &*sink))
                        {
                            // Device unplugged or switched: drop the stream and re-activate.
                            tracing::warn!(%e, "game audio capture stopped");
                            let failed_pid = current;
                            stream = None;
                            current = 0;
                            if endpoint {
                                endpoint_retry_at = zc_win::clock::now() + Hns::from_secs(1);
                            } else {
                                pid_retry.record_failure(failed_pid, zc_win::clock::now());
                            }
                        }
                    }
                    None => std::thread::sleep(Duration::from_millis(100)),
                }
            }
            encode.finish(&*sink);
        })?);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            worker.stop();
        }
    }

    fn set_target_process(&mut self, pid: Option<u32>) {
        self.target.store(pid.unwrap_or(0), Ordering::Relaxed);
    }
}
