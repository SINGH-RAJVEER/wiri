//! Live-preview fixture: a DXGI flip-model window that renders like a game does.
//!
//! It presents every vsync and, like most engines, stops rendering while `Present`
//! reports `DXGI_STATUS_OCCLUDED` (polling with `DXGI_PRESENT_TEST` until it may draw
//! again). The probe reads two window properties from outside the process:
//!
//! * `FlipProbeFrames`   frames actually rendered and presented;
//! * `FlipProbeOccluded` presents that came back `DXGI_STATUS_OCCLUDED`.
//!
//! A thumbnail of this window is live exactly while `FlipProbeFrames` keeps rising.
//!
//! `cargo run --example flip_probe -- <tag> [--borderless]`: `--borderless` makes a
//! `WS_POPUP` window that covers the primary monitor, the way a borderless-fullscreen
//! game does.

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() -> windows::core::Result<()> {
    win::run()
}

#[cfg(windows)]
mod win {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use windows::core::{w, Interface, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{
        DXGI_STATUS_OCCLUDED, HANDLE, HMODULE, HWND, LPARAM, LRESULT, WPARAM,
    };
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView,
        ID3D11Texture2D, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN,
        DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_PRESENT, DXGI_PRESENT_TEST,
        DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
        DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetSystemMetrics, LoadCursorW,
        PeekMessageW, PostQuitMessage, RegisterClassExW, SetPropW, ShowWindow,
        TranslateMessage, CW_USEDEFAULT, IDC_ARROW, MSG, PM_REMOVE, SM_CXSCREEN, SM_CYSCREEN,
        SW_SHOW, WINDOW_EX_STYLE, WM_DESTROY, WM_QUIT, WM_SIZE, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
        WS_POPUP, WS_VISIBLE,
    };

    static RESIZED: AtomicBool = AtomicBool::new(false);

    extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        match msg {
            WM_SIZE => {
                RESIZED.store(true, Ordering::Relaxed);
                LRESULT(0)
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
        }
    }

    fn set_counter(hwnd: HWND, name: PCWSTR, value: u64) {
        // A property is readable from any process in the session (it is how the probe
        // reads these counters without the title churn a SetWindowText would cause).
        unsafe {
            let _ = SetPropW(hwnd, name, HANDLE(value as usize as *mut _));
        }
    }

    fn target(
        device: &ID3D11Device,
        swap: &IDXGISwapChain1,
    ) -> windows::core::Result<ID3D11RenderTargetView> {
        unsafe {
            let buffer: ID3D11Texture2D = swap.GetBuffer(0)?;
            let mut view = None;
            device.CreateRenderTargetView(&buffer, None, Some(&mut view))?;
            Ok(view.expect("render target view"))
        }
    }

    pub fn run() -> windows::core::Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let borderless = args.iter().any(|a| a == "--borderless");
        let tag = args
            .iter()
            .find(|a| !a.starts_with("--"))
            .cloned()
            .unwrap_or_else(|| "probe".into());
        unsafe {
            let instance: HMODULE = GetModuleHandleW(None)?;
            let class = w!("WiriFlipProbe");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let title = HSTRING::from(format!("flip-probe {tag}"));
            let (style, x, y, width, height) = if borderless {
                let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
                (WS_POPUP | WS_VISIBLE, 0, 0, w, h)
            } else {
                (WS_OVERLAPPEDWINDOW | WS_VISIBLE, CW_USEDEFAULT, CW_USEDEFAULT, 800, 600)
            };
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                &title,
                style,
                x,
                y,
                width,
                height,
                None,
                None,
                instance,
                None,
            )?;
            let _ = ShowWindow(hwnd, SW_SHOW);

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let (device, context) = (device.unwrap(), context.unwrap());
            let factory: IDXGIFactory2 = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 0,
                Height: 0,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let swap = factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)?;
            let mut view = Some(target(&device, &swap)?);

            let (frames_name, occluded_name) = (w!("FlipProbeFrames"), w!("FlipProbeOccluded"));
            let (mut frames, mut occluded) = (0u64, 0u64);
            let mut waiting = false;
            let started = Instant::now();
            let mut msg = MSG::default();
            loop {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return Ok(());
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if RESIZED.swap(false, Ordering::Relaxed) {
                    // ResizeBuffers fails while a view still references a buffer.
                    drop(view.take());
                    context.ClearState();
                    swap.ResizeBuffers(
                        0,
                        0,
                        0,
                        DXGI_FORMAT_UNKNOWN,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )?;
                    view = Some(target(&device, &swap)?);
                }
                if waiting {
                    // What engines do while occluded: test, don't draw, sleep a frame.
                    if swap.Present(0, DXGI_PRESENT_TEST) == DXGI_STATUS_OCCLUDED {
                        std::thread::sleep(Duration::from_millis(16));
                        continue;
                    }
                    waiting = false;
                }
                // A colour that changes every frame, so a frozen thumbnail is obvious.
                let t = started.elapsed().as_secs_f32();
                let color = [
                    0.5 + 0.5 * t.sin(),
                    0.5 + 0.5 * (t * 1.3).sin(),
                    0.5 + 0.5 * (t * 1.7).sin(),
                    1.0,
                ];
                if let Some(view) = &view {
                    context.ClearRenderTargetView(view, &color);
                }
                let result = swap.Present(1, DXGI_PRESENT(0));
                if result == DXGI_STATUS_OCCLUDED {
                    occluded += 1;
                    waiting = true;
                    set_counter(hwnd, occluded_name, occluded);
                } else {
                    result.ok()?;
                    frames += 1;
                    set_counter(hwnd, frames_name, frames);
                }
            }
        }
    }
}
