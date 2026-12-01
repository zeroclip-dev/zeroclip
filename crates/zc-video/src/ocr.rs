//! Text off a captured frame, with Windows' built-in OCR
//! ([`Windows.Media.Ocr`](https://learn.microsoft.com/en-us/uwp/api/windows.media.ocr.ocrengine)).
//! It works offline in the user's profile languages, if Windows has that language's OCR pack.

use std::cell::RefCell;

use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use zc_win::com::Apartment;

thread_local! {
    /// The engine and the apartment it lives in, made on first use by the calling thread. The
    /// engine comes first so it is dropped before the apartment.
    static OCR: RefCell<Option<(OcrEngine, Apartment)>> = const { RefCell::new(None) };
}

/// The text in a tightly packed BGRA picture, or `None` when OCR isn't available or failed.
/// Blocks while Windows recognises, so call it from a worker thread.
pub(crate) fn read_text(bgra: &[u8], width: u32, height: u32) -> Option<String> {
    OCR.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            let apartment = Apartment::multithreaded().ok()?;
            let engine = OcrEngine::TryCreateFromUserProfileLanguages().ok()?;
            *cell = Some((engine, apartment));
        }
        let (engine, _) = cell.as_ref()?;
        recognize(engine, bgra, width, height)
            .map_err(|error| tracing::debug!(%error, "OCR failed"))
            .ok()
    })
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
