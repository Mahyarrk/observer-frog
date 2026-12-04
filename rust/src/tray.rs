//! A tray icon, so a head with no window still shows it is running.
//!
//! Windows only. The service is started by Task Scheduler in the operator's session, so it *can* own a
//! tray icon; without one the only evidence it is alive is a port answering.
//!
//! Right-click gives **Exit**, which ends the process. It does not remove the installation: the task
//! stays, so the next sign-in starts it again.

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DispatchMessageW, GetCursorPos, GetMessageW, PostQuitMessage, RegisterClassW,
    SetForegroundWindow, TrackPopupMenu, TranslateMessage, ICONINFO,
    MSG, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CONTEXTMENU, WM_DESTROY, WM_RBUTTONUP,
    WNDCLASSW, WS_OVERLAPPED,
};

const TRAY_ID: u32 = 1;
const WM_TRAY: u32 = WM_APP + 1;
const ID_EXIT: usize = 1;

/// Draw the icon into a message-only window on its own thread.
///
/// Called once, on the serving path only: a CLI subcommand has no process to keep alive and should
/// not leave an icon behind.
pub fn spawn() {
    std::thread::spawn(|| unsafe { run() });
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[allow(non_snake_case)]
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            // The mouse message arrives in the low word of lParam.
            let event = (lp as u32) & 0xffff;
            if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                let menu = CreatePopupMenu();
                let label = wide("Exit observer-frog");
                AppendMenuW(menu, 0, ID_EXIT, label.as_ptr());
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                // A popup menu shown from a tray icon needs the owner foregrounded, or it stays up
                // after a click elsewhere.
                SetForegroundWindow(hwnd);
                // RETURNCMD hands the chosen id back instead of posting WM_COMMAND, so there is no
                // second message to route.
                let chosen = TrackPopupMenu(
                    menu,
                    TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_RETURNCMD,
                    pt.x,
                    pt.y,
                    0,
                    hwnd,
                    std::ptr::null(),
                );
                DestroyMenu(menu);
                if chosen as usize == ID_EXIT {
                    std::process::exit(0);
                }
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn run() {
    let hinstance = GetModuleHandleW(std::ptr::null());
    let class = wide("ObserverFrogTray");

    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class.as_ptr(),
    };
    if RegisterClassW(&wc) == 0 {
        return;
    }

    let title = wide("observer-frog");
    let hwnd = CreateWindowExW(
        0,
        class.as_ptr(),
        title.as_ptr(),
        WS_OVERLAPPED,
        0,
        0,
        0,
        0,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        hinstance,
        std::ptr::null_mut(),
    );
    if hwnd.is_null() {
        return;
    }

    let icon = frog_icon();
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ID;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = icon;
    for (i, c) in "observer-frog".encode_utf16().enumerate().take(127) {
        nid.szTip[i] = c;
    }
    Shell_NotifyIconW(NIM_ADD, &nid);

    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    Shell_NotifyIconW(NIM_DELETE, &nid);
}

/// A 32px frog: green blob, two eyes, a smile. Drawn in code so the binary stays one file with no
/// resource script and no asset to ship.
unsafe fn frog_icon() -> windows_sys::Win32::UI::WindowsAndMessaging::HICON {
    const N: i32 = 32;
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: N,
        // Negative height: top-down rows, so y grows downwards and the maths below stays readable.
        biHeight: -N,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };

    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let colour = CreateDIBSection(
        std::ptr::null_mut(),
        &bmi,
        DIB_RGB_COLORS,
        &mut bits,
        std::ptr::null_mut(),
        0,
    );
    if colour.is_null() || bits.is_null() {
        return std::ptr::null_mut();
    }

    let px = bits as *mut u8;
    let mut put = |x: i32, y: i32, r: u8, g: u8, b: u8, a: u8| {
        if x < 0 || y < 0 || x >= N || y >= N {
            return;
        }
        let i = ((y * N + x) * 4) as isize;
        *px.offset(i) = b;
        *px.offset(i + 1) = g;
        *px.offset(i + 2) = r;
        *px.offset(i + 3) = a;
    };
    let disc = |cx: i32, cy: i32, rad: i32, c: (u8, u8, u8, u8)| {
        for y in 0..N {
            for x in 0..N {
                let dx = x - cx;
                let dy = y - cy;
                if dx * dx + dy * dy <= rad * rad {
                    put(x, y, c.0, c.1, c.2, c.3);
                }
            }
        }
    };

    let body = (52, 168, 83, 255);
    let eye = (32, 120, 58, 255);
    let white = (250, 250, 250, 255);
    let pupil = (18, 20, 18, 255);

    disc(16, 19, 12, body);
    disc(10, 9, 7, body);
    disc(22, 9, 7, body);
    disc(10, 9, 5, white);
    disc(22, 9, 5, white);
    disc(10, 10, 2, pupil);
    disc(22, 10, 2, pupil);
    // Nostrils, then a mouth that dips in the middle.
    disc(14, 16, 1, eye);
    disc(18, 16, 1, eye);
    for x in 9..24 {
        let dy = (((x - 16i32).abs()) as f32 / 3.0) as i32;
        put(x, 23 + dy, eye.0, eye.1, eye.2, 255);
    }

    // An all-zero AND mask: with a 32bpp colour bitmap the alpha channel decides transparency.
    let mask = CreateBitmap(N, N, 1, 1, std::ptr::null());

    let info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: colour,
    };
    let icon = CreateIconIndirect(&info);

    DeleteObject(colour as _);
    DeleteObject(mask as _);
    icon
}
