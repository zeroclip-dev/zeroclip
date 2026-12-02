//! Text off a captured frame, with Windows' built-in OCR
//! ([`Windows.Media.Ocr`](https://learn.microsoft.com/en-us/uwp/api/windows.media.ocr.ocrengine)).
//! It works offline in the user's profile languages, if Windows has that language's OCR pack.
//!
//! Runs on a dedicated worker thread that owns its WinRT [`Apartment`] and [`OcrEngine`] on its
//! stack, avoiding TLS destructors tearing down WinRT objects after COM/WinRT uninitialization.

use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Mutex, OnceLock};

use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use zc_win::com::Apartment;

struct OcrRequest {
    bgra: Vec<u8>,
    width: u32,
    height: u32,
    reply: SyncSender<Option<String>>,
}

static WORKER: OnceLock<Option<Mutex<Sender<OcrRequest>>>> = OnceLock::new();

fn spawn_worker() -> Option<Mutex<Sender<OcrRequest>>> {
    let (tx, rx) = mpsc::channel::<OcrRequest>();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<bool>(1);
    std::thread::Builder::new()
        .name("zc-ocr".into())
        .spawn(move || {
            // `_apartment` declared first so `engine` drops before the apartment unwinds.
            let Ok(_apartment) = Apartment::multithreaded() else {
                let _ = ready_tx.send(false);
                return;
            };
            let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() else {
                let _ = ready_tx.send(false);
                return;
            };
            let _ = ready_tx.send(true);
            while let Ok(req) = rx.recv() {
                let text = recognize(&engine, &req.bgra, req.width, req.height)
                    .map_err(|error| tracing::debug!(%error, "OCR failed"))
                    .ok();
                let _ = req.reply.send(text);
            }
        })
        .ok()?;
    ready_rx.recv().ok()?.then(|| Mutex::new(tx))
}

/// The text in a tightly packed BGRA picture, or `None` when OCR isn't available or failed.
/// Blocks while the OCR worker recognises, so call it from a background thread.
pub(crate) fn read_text(bgra: Vec<u8>, width: u32, height: u32) -> Option<String> {
    let tx = WORKER.get_or_init(spawn_worker).as_ref()?;
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    tx.lock().ok()?.send(OcrRequest { bgra, width, height, reply: reply_tx }).ok()?;
    reply_rx.recv().ok()?
}

fn recognize(
    engine: &OcrEngine,
    bgra: &[u8],
    width: u32,
    height: u32,
) -> windows::core::Result<String> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(bgra)?;
    let buffer = writer.DetachBuffer()?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        i32::try_from(width).unwrap_or(i32::MAX),
        i32::try_from(height).unwrap_or(i32::MAX),
    )?;
    let result = engine.RecognizeAsync(&bitmap)?.join()?;
    Ok(result.Text()?.to_string())
}
