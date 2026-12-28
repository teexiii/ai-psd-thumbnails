//! Diagnostic host: drives the REGISTERED preview handler out-of-process, the
//! way Explorer does (CLSCTX_LOCAL_SERVER -> prevhost.exe), timing every call.
//!
//! Usage: cargo run -p ai-psd-thumbnails-shell --example preview_host -- <file> [inproc] [nopump] [{clsid}]
//!
//! After DoPreview the window is pumped briefly, then the screen is sampled to
//! report whether anything other than the host's magenta background was painted.

use std::time::{Duration, Instant};

use windows::core::{w, Interface, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, GetDC, GetPixel, ReleaseDC};
use windows::Win32::System::Com::{
    CLSIDFromString, CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER,
    COINIT_APARTMENTTHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::IInitializeWithStream;
use windows::Win32::UI::Shell::{IPreviewHandler, SHCreateStreamOnFileEx};
use windows::Win32::UI::WindowsAndMessaging::*;

const MAGENTA: COLORREF = COLORREF(0x00FF00FF);
const ORIGIN: i32 = 50;
const SIZE: i32 = 400;

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// Run one COM call, printing before and after so a hang names its culprit.
fn step<T>(name: &str, f: impl FnOnce() -> windows::core::Result<T>) -> windows::core::Result<T> {
    println!("-> {name}");
    let t = Instant::now();
    let r = f();
    match &r {
        Ok(_) => println!("<- {name}: OK in {:?}", t.elapsed()),
        Err(e) => println!("<- {name}: {e:?} in {:?}", t.elapsed()),
    }
    r
}

fn pump(d: Duration) {
    let end = Instant::now() + d;
    let mut msg = MSG::default();
    while Instant::now() < end {
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn create_host_window() -> windows::core::Result<HWND> {
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: w!("PreviewHostExample"),
            hbrBackground: CreateSolidBrush(MAGENTA),
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_TOPMOST,
            w!("PreviewHostExample"),
            PCWSTR::null(),
            WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN,
            ORIGIN,
            ORIGIN,
            SIZE,
            SIZE,
            None,
            None,
            None,
            None,
        )
    }
}

fn main() -> windows::core::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = args.first().expect("usage: preview_host <file> [inproc] [nopump] [{clsid}]");
    let ctx = if args.iter().any(|a| a == "inproc") {
        CLSCTX_INPROC_SERVER
    } else {
        CLSCTX_LOCAL_SERVER
    };
    let clsid: GUID = match args.iter().find(|a| a.starts_with('{')) {
        Some(s) => unsafe { CLSIDFromString(&HSTRING::from(s.as_str()))? },
        None => GUID::from_u128(0x2CFC1F9E_0B23_48C3_AE46_29025209D0D4),
    };

    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let hwnd = if args.iter().any(|a| a == "nopump") {
            // The host window lives on a thread that never pumps messages, so
            // any message the handler sends to it synchronously blocks forever.
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let h = create_host_window().expect("host window");
                pump(Duration::from_millis(200));
                tx.send(h.0 as isize).unwrap();
                std::thread::sleep(Duration::from_secs(3600));
            });
            HWND(rx.recv().unwrap() as *mut _)
        } else {
            create_host_window()?
        };
        pump(Duration::from_millis(200));

        let handler: IPreviewHandler =
            step("CoCreateInstance", || CoCreateInstance(&clsid, None, ctx))?;
        let init: IInitializeWithStream = step("QI IInitializeWithStream", || handler.cast())?;
        let stream =
            SHCreateStreamOnFileEx(&HSTRING::from(path.as_str()), STGM_READ.0, 0, false, None)?;
        step("Initialize", || init.Initialize(&stream, STGM_READ.0))?;
        let rc = RECT { left: 0, top: 0, right: SIZE, bottom: SIZE };
        step("SetWindow", || handler.SetWindow(hwnd, &rc))?;
        step("SetRect", || handler.SetRect(&rc))?;
        step("DoPreview", || handler.DoPreview())?;
        // Resize while the child window exists, as dragging the pane splitter does.
        let half = RECT { right: SIZE / 2, ..rc };
        step("SetRect (shrink)", || handler.SetRect(&half))?;
        step("SetRect (restore)", || handler.SetRect(&rc))?;
        pump(Duration::from_millis(1500));

        println!("child window: {:?}", GetWindow(hwnd, GW_CHILD));
        // Sample the composited screen: the child belongs to another process.
        let dc = GetDC(None);
        let painted = (0..400)
            .filter(|i| {
                let (x, y) = (ORIGIN + (i % 20) * 20 + 10, ORIGIN + (i / 20) * 20 + 10);
                GetPixel(dc, x, y) != MAGENTA
            })
            .count();
        ReleaseDC(None, dc);
        println!("painted samples: {painted}/400");
        let _ = step("Unload", || handler.Unload());
    }
    Ok(())
}
