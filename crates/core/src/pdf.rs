//! PDF page-1 → RGBA via pdfium-render.
//!
//! pdfium is bound ONCE per process via `OnceLock`. The `thread_safe` feature on
//! pdfium-render wraps every FFI call in a global mutex, providing process-wide
//! call serialization required because multiple STA threads can share this instance.
//!
//! Initialization is serialized by a `Mutex` to prevent a race between two concurrent
//! first-decode calls: `pdfium_render::Pdfium::new` asserts (panics) if bindings are
//! already set internally, so the check-then-set window must be held under a lock.
//!
//! The pdfium.dll path is supplied via the `PDFIUM_DLL_PATH` environment variable
//! (tests) or injected by the shell crate at startup (co-located with the DLL).

use std::sync::{Mutex, OnceLock};

use pdfium_render::prelude::*;

use crate::{CoreError, DecodedImage};

// ── Process-wide pdfium singleton ────────────────────────────────────────────

static PDFIUM: OnceLock<Pdfium> = OnceLock::new();

/// Serializes the bind+set window so two concurrent first-callers cannot both
/// see `PDFIUM.get().is_none()` and both try `Pdfium::new` (which would panic
/// on the second attempt because pdfium-render 0.9.1 asserts BINDINGS unset).
static INIT_LOCK: Mutex<()> = Mutex::new(());

/// Initialise the pdfium singleton from a DLL path.
///
/// Safe to call multiple times from multiple threads; the first bind wins.
/// Subsequent calls are no-ops regardless of the path supplied.
pub fn init(dll_path: &str) -> Result<(), CoreError> {
    // Fast path: already initialised (avoids lock contention on all subsequent calls).
    if PDFIUM.get().is_some() {
        return Ok(());
    }

    // Slow path: hold the init lock across the entire check-bind-set sequence.
    // This guarantees only one thread calls `Pdfium::new`, which would panic if
    // called twice (pdfium-render 0.9.1 asserts its internal BINDINGS is empty).
    let _guard = INIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    // Re-check after acquiring the lock; another thread may have finished first.
    if PDFIUM.get().is_some() {
        return Ok(());
    }

    let bindings = Pdfium::bind_to_library(
        Pdfium::pdfium_platform_library_name_at_path(dll_path),
    )
    .map_err(|e| CoreError::Pdf(format!("bind pdfium at {dll_path:?}: {e}")))?;
    // `set` returns Err if another thread already initialised; treat both as success.
    let _ = PDFIUM.set(Pdfium::new(bindings));
    Ok(())
}

/// Attempt to auto-initialise by searching, in order: the `PDFIUM_DLL_PATH`
/// environment variable (a directory), the executable's own directory, then
/// `third_party/bin` relative to the working directory (dev/CLI runs).
/// Returns `CoreError::NoThumbnail` (not a hard error) when no candidate
/// works, so callers can gracefully degrade when the DLL is not present.
fn ensure_init() -> Result<(), CoreError> {
    if PDFIUM.get().is_some() {
        return Ok(());
    }

    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("PDFIUM_DLL_PATH") {
        candidates.push(p.into());
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.to_path_buf());
        }
    }
    candidates.push("third_party/bin".into());

    for dir in &candidates {
        if dir.join("pdfium.dll").is_file() && init(&dir.to_string_lossy()).is_ok() {
            return Ok(());
        }
    }
    Err(CoreError::NoThumbnail)
}


// ── Illustrator placeholder detection ────────────────────────────────────────

/// Detect the notice page Illustrator writes when "Create PDF Compatible File"
/// is off ("This is an Adobe Illustrator File that was saved without PDF
/// Content…").
///
/// The wording is localized, so match the structure instead: the page consists
/// solely of one text-only form XObject stamped repeatedly in a grid. Real
/// artwork has top-level paths, images or text, or differing forms.
fn is_illustrator_placeholder(page: &PdfPage) -> bool {
    /// Illustrator stamps 8 copies; bound the scan so artwork made of a huge
    /// number of forms is not walked.
    const COPIES: std::ops::RangeInclusive<usize> = 2..=64;

    let objects = page.objects();
    if !COPIES.contains(&objects.len()) {
        return false;
    }

    // (text object count, width, height) of the first copy.
    let mut first: Option<(usize, f32, f32)> = None;
    for object in objects.iter() {
        let Some(form) = object.as_x_object_form_object() else {
            return false;
        };
        if form.is_empty() || form.iter().any(|o| o.object_type() != PdfPageObjectType::Text) {
            return false;
        }
        let (Ok(w), Ok(h)) = (object.width(), object.height()) else {
            return false;
        };
        let (len, w, h) = (form.len(), w.value, h.value);
        match first {
            None => first = Some((len, w, h)),
            Some((l0, w0, h0)) => {
                if len != l0 || (w - w0).abs() > 1.0 || (h - h0).abs() > 1.0 {
                    return false;
                }
            }
        }
    }
    true
}

// ── Public render API ─────────────────────────────────────────────────────────

/// Render page 0 (first page) of a PDF document supplied as raw bytes.
/// Returns a `DecodedImage` at the requested `size` × `size` bounding box, or the
/// embedded XMP thumbnail (at its native size) when page 1 is Illustrator's
/// "saved without PDF content" notice.
pub fn render_page1(data: &[u8], size: u32) -> Result<DecodedImage, CoreError> {
    ensure_init()?;

    let pdfium = PDFIUM.get().expect("pdfium initialised above");

    let doc = pdfium
        .load_pdf_from_byte_slice(data, None)
        .map_err(|e| CoreError::Pdf(format!("load PDF: {e}")))?;

    let page = doc
        .pages()
        .get(0)
        .map_err(|e| CoreError::Pdf(format!("get page 0: {e}")))?;

    // Illustrator files saved without PDF content only carry a notice on page 1;
    // the real artwork preview is the XMP thumbnail.
    if is_illustrator_placeholder(&page) {
        if let Some(img) = crate::xmp::extract_xmp_thumbnail(data) {
            return Ok(img);
        }
    }

    // Compute render dimensions preserving aspect ratio within the size × size square.
    let page_width = page.width().value;
    let page_height = page.height().value;
    let (rw, rh) = if page_width <= 0.0 || page_height <= 0.0 {
        (size, size)
    } else {
        let scale = (size as f32) / page_width.max(page_height);
        let w = ((page_width * scale) as u32).max(1);
        let h = ((page_height * scale) as u32).max(1);
        (w, h)
    };

    let bitmap = page
        .render_with_config(
            &PdfRenderConfig::new()
                .set_target_width(rw as i32)
                .set_target_height(rh as i32),
        )
        .map_err(|e| CoreError::Pdf(format!("render page: {e}")))?;

    // as_rgba_bytes() normalises BGRA/BGRx → straight RGBA regardless of
    // the internal pdfium bitmap format.
    let rgba = bitmap.as_rgba_bytes();
    let expected = (rw * rh * 4) as usize;
    if rgba.len() != expected {
        return Err(CoreError::Pdf(format!(
            "unexpected bitmap size: {} (expected {expected})",
            rgba.len(),
        )));
    }

    Ok(DecodedImage { width: rw, height: rh, rgba })
}
