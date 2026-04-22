#![windows_subsystem = "console"]

use std::mem::size_of;
use windows::{
    Foundation::TypedEventHandler,
    Graphics::Capture::*,
    Graphics::DirectX::DirectXPixelFormat,
    Graphics::RectInt32,
    Win32::Foundation::*,
    Win32::Graphics::Direct3D::*,
    Win32::Graphics::Direct3D11::*,
    Win32::Graphics::Dxgi::Common::*,
    Win32::Graphics::Dxgi::*,
    Win32::Graphics::Gdi::*,
    Win32::System::LibraryLoader::GetModuleHandleW,
    Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    },
    Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop,
    Win32::System::WinRT::*,
    Win32::UI::HiDpi::*,
    Win32::UI::WindowsAndMessaging::*,
    core::*,
};
use windows_collections::IVectorView;

const WM_FRAME_ARRIVED: u32 = WM_USER + 1;
const CMD_TOGGLE_DIRTY_RECTS: u16 = 1;
const CMD_TOGGLE_HIDE: u16 = 2;
const CMD_TOGGLE_AOT: u16 = 3;

struct AppState {
    d3d_context: ID3D11DeviceContext,
    swapchain: IDXGISwapChain1,
    frame_pool: Direct3D11CaptureFramePool,
    accum_tex: ID3D11Texture2D,
    dirty_rects: bool,
    hidden_from_capture: bool,
    always_on_top: bool,
    held_frame: Option<Direct3D11CaptureFrame>,
    _session: GraphicsCaptureSession,
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState;

        match msg {
            WM_FRAME_ARRIVED => {
                if !state_ptr.is_null() {
                    let state = &mut *state_ptr;
                    // Drain every pending frame into the accumulation buffer so we
                    // never stall behind the pool under contention, then present once.
                    // Each new frame replaces held_frame, releasing the previous one
                    // only after its successor is in hand — stressing the pool.
                    let mut had_frame = false;
                    loop {
                        match state.frame_pool.TryGetNextFrame() {
                            Ok(frame) => {
                                let _ = accumulate_frame(state, &frame);
                                state.held_frame = Some(frame);
                                had_frame = true;
                            }
                            Err(_) => break,
                        }
                    }
                    if had_frame {
                        let _ = present_accum(state);
                    }
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                if !state_ptr.is_null() {
                    let state = &mut *state_ptr;
                    match (wparam.0 & 0xFFFF) as u16 {
                        CMD_TOGGLE_DIRTY_RECTS => {
                            state.dirty_rects = !state.dirty_rects;
                            println!("dirty rects: {}", state.dirty_rects);
                        }
                        CMD_TOGGLE_HIDE => {
                            state.hidden_from_capture = !state.hidden_from_capture;
                            let affinity = if state.hidden_from_capture {
                                WDA_EXCLUDEFROMCAPTURE
                            } else {
                                WDA_NONE
                            };
                            let _ = SetWindowDisplayAffinity(hwnd, affinity);
                            println!("hidden from capture: {}", state.hidden_from_capture);
                        }
                        CMD_TOGGLE_AOT => {
                            state.always_on_top = !state.always_on_top;
                            let insert_after = if state.always_on_top {
                                HWND_TOPMOST
                            } else {
                                HWND_NOTOPMOST
                            };
                            let _ = SetWindowPos(
                                hwnd,
                                Some(insert_after),
                                0,
                                0,
                                0,
                                0,
                                SWP_NOMOVE | SWP_NOSIZE,
                            );
                            println!("always on top: {}", state.always_on_top);
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_DESTROY => {
                if !state_ptr.is_null() {
                    drop(Box::from_raw(state_ptr));
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn collect_regions(view: IVectorView<RectInt32>) -> Vec<RectInt32> {
    view.into_iter().map(|a| a.clone()).collect()
}

// Parses `--hwnd <hex>` / `--hwnd=<hex>` from argv. Hex accepts an optional
// `0x` prefix. Returns Ok(None) when no target is specified (monitor capture).
fn parse_target_hwnd() -> std::result::Result<Option<HWND>, String> {
    let mut args = std::env::args().skip(1);
    let mut raw: Option<String> = None;
    while let Some(arg) = args.next() {
        if let Some(v) = arg.strip_prefix("--hwnd=") {
            raw = Some(v.to_string());
        } else if arg == "--hwnd" {
            raw = Some(
                args.next()
                    .ok_or_else(|| "--hwnd requires a value".to_string())?,
            );
        } else {
            return Err(format!("unknown argument: {}", arg));
        }
    }
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(&s);
    let bits = usize::from_str_radix(trimmed, 16)
        .map_err(|e| format!("invalid --hwnd hex value {:?}: {}", s, e))?;
    Ok(Some(HWND(bits as *mut _)))
}

// Copies changed content from one WGC frame into the accumulation texture.
// Uses per-rect CopySubresourceRegion when dirty regions are available so that
// we can merge multiple frames without overwriting areas that haven't changed.
// Falls back to a full CopyResource when no regions are reported.
unsafe fn accumulate_frame(state: &AppState, frame: &Direct3D11CaptureFrame) -> Result<()> {
    unsafe {
        let surface = frame.Surface()?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
        let frame_tex: ID3D11Texture2D = access.GetInterface()?;

        let regions = frame.DirtyRegions().ok().map(collect_regions);
        println!("regions: {:?}", regions);

        match regions {
            Some(rects) if !rects.is_empty() => {
                for rect in &rects {
                    let src_box = D3D11_BOX {
                        left: rect.X as u32,
                        top: rect.Y as u32,
                        front: 0,
                        right: (rect.X + rect.Width) as u32,
                        bottom: (rect.Y + rect.Height) as u32,
                        back: 1,
                    };
                    state.d3d_context.CopySubresourceRegion(
                        &state.accum_tex,
                        0,
                        rect.X as u32,
                        rect.Y as u32,
                        0,
                        &frame_tex,
                        0,
                        Some(&src_box),
                    );
                    if state.dirty_rects {
                        draw_dirty_border(&state.d3d_context, &state.accum_tex, rect);
                    }
                }
            }
            _ => {
                state.d3d_context.CopyResource(&state.accum_tex, &frame_tex);
            }
        }
        Ok(())
    }
}

// Paints a 2-pixel magenta border on the outside edge of a dirty rect directly
// into the accumulation texture via UpdateSubresource. The top/bottom strips
// span the full outer width so they cover the corners; left/right fill only
// the band between them. Strips are clamped to the texture bounds.
unsafe fn draw_dirty_border(ctx: &ID3D11DeviceContext, tex: &ID3D11Texture2D, rect: &RectInt32) {
    unsafe {
        // BGRA8 magenta: B=0xFF G=0x00 R=0xFF A=0xFF
        const M: [u8; 4] = [0xFF, 0x00, 0xFF, 0xFF];
        const B: u32 = 2;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut desc);

        let ix0 = rect.X as u32;
        let iy0 = rect.Y as u32;
        let ix1 = (rect.X + rect.Width) as u32;
        let iy1 = (rect.Y + rect.Height) as u32;
        let ox0 = ix0.saturating_sub(B);
        let oy0 = iy0.saturating_sub(B);
        let ox1 = (ix1 + B).min(desc.Width);
        let oy1 = (iy1 + B).min(desc.Height);

        let outer_w = ox1 - ox0;
        let top_h = iy0 - oy0;
        let bottom_h = oy1 - iy1;
        let left_w = ix0 - ox0;
        let right_w = ox1 - ix1;

        // One buffer sized for the largest strip we'll upload (row-major magenta).
        let max_pixels =
            (outer_w * top_h.max(bottom_h)).max((iy1 - iy0) * left_w.max(right_w)) as usize;
        if max_pixels == 0 {
            return;
        }
        let buf: Vec<u8> = M.iter().copied().cycle().take(max_pixels * 4).collect();
        let ptr: *const _ = buf.as_ptr().cast();

        // top strip (full outer width, covers top corners)
        if top_h > 0 {
            let b = D3D11_BOX {
                left: ox0,
                top: oy0,
                front: 0,
                right: ox1,
                bottom: iy0,
                back: 1,
            };
            ctx.UpdateSubresource(tex, 0, Some(&b), ptr, outer_w * 4, 0);
        }

        // bottom strip (full outer width, covers bottom corners)
        if bottom_h > 0 {
            let b = D3D11_BOX {
                left: ox0,
                top: iy1,
                front: 0,
                right: ox1,
                bottom: oy1,
                back: 1,
            };
            ctx.UpdateSubresource(tex, 0, Some(&b), ptr, outer_w * 4, 0);
        }

        // left strip (only the middle band; corners are handled above)
        if left_w > 0 {
            let b = D3D11_BOX {
                left: ox0,
                top: iy0,
                front: 0,
                right: ix0,
                bottom: iy1,
                back: 1,
            };
            ctx.UpdateSubresource(tex, 0, Some(&b), ptr, left_w * 4, 0);
        }

        // right strip
        if right_w > 0 {
            let b = D3D11_BOX {
                left: ix1,
                top: iy0,
                front: 0,
                right: ox1,
                bottom: iy1,
                back: 1,
            };
            ctx.UpdateSubresource(tex, 0, Some(&b), ptr, right_w * 4, 0);
        }
    }
}

// Copies the accumulation texture to the swapchain back buffer and presents.
unsafe fn present_accum(state: &AppState) -> Result<()> {
    unsafe {
        let back_buf: ID3D11Texture2D = state.swapchain.GetBuffer(0)?;
        state.d3d_context.CopyResource(&back_buf, &state.accum_tex);
        state.swapchain.Present(0, DXGI_PRESENT(0)).ok()
    }
}

fn main() -> Result<()> {
    let target_hwnd = match parse_target_hwnd() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {}", e);
            eprintln!("usage: wgcpreview [--hwnd <hex>]");
            std::process::exit(2);
        }
    };

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        RoInitialize(RO_INIT_MULTITHREADED)?;

        // Primary monitor dimensions
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(hmon, &mut mi).ok()?;
        let mon_w = (mi.rcMonitor.right - mi.rcMonitor.left) as u32;
        let mon_h = (mi.rcMonitor.bottom - mi.rcMonitor.top) as u32;

        // WGC capture item: target window when --hwnd was given, primary
        // monitor otherwise. Created before the preview window so we can size
        // the preview to match the capture's aspect ratio.
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = match target_hwnd {
            Some(h) => interop.CreateForWindow(h)?,
            None => interop.CreateForMonitor(hmon)?,
        };
        let item_size = item.Size()?;
        let cap_w = (item_size.Width.max(1)) as u32;
        let cap_h = (item_size.Height.max(1)) as u32;

        // Fit the capture's aspect into a half-monitor box. DXGI_SCALING_STRETCH
        // otherwise distorts window captures whose aspect differs from the monitor's.
        let max_w = mon_w / 2;
        let max_h = mon_h / 2;
        let (client_w, client_h) = if cap_w * max_h > cap_h * max_w {
            (max_w, ((cap_h as u64 * max_w as u64) / cap_w as u64) as u32)
        } else {
            (((cap_w as u64 * max_h as u64) / cap_h as u64) as u32, max_h)
        };
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let mut wr = RECT {
            left: 0,
            top: 0,
            right: client_w as i32,
            bottom: client_h as i32,
        };
        AdjustWindowRect(&mut wr, style, false)?;
        let win_w = wr.right - wr.left;
        let win_h = wr.bottom - wr.top;

        // Window class
        let hinstance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class_name = w!("WgcPreviewClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            class_name,
            w!("WGC Preview"),
            style,
            0,
            0,
            win_w,
            win_h,
            None,
            None,
            Some(hinstance),
            None,
        )?;

        // D3D11 device
        let mut device: Option<ID3D11Device> = None;
        let mut d3d_context: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut d3d_context),
        )?;
        let device = device.unwrap();
        let d3d_context = d3d_context.unwrap();

        // WinRT device wrapper
        let dxgi_device: IDXGIDevice = device.cast()?;
        let winrt_device = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)?
            .cast::<windows::Graphics::DirectX::Direct3D11::IDirect3DDevice>()?;

        // DXGI swapchain at full monitor resolution — DXGI_SCALING_STRETCH lets DWM
        // downscale to the half-size window without needing a blit shader.
        let dxgi_factory: IDXGIFactory2 = {
            let adapter: IDXGIAdapter = dxgi_device.GetAdapter()?;
            adapter.GetParent()?
        };
        let swap_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: cap_w,
            Height: cap_h,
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
        let swapchain =
            dxgi_factory.CreateSwapChainForHwnd(&device, hwnd, &swap_desc, None, None)?;
        dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;

        // Accumulation texture — same size as the swapchain, no special bind flags.
        // Frames are merged into this before each present.
        let accum_desc = D3D11_TEXTURE2D_DESC {
            Width: cap_w,
            Height: cap_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut accum_tex: Option<ID3D11Texture2D> = None;
        device.CreateTexture2D(&accum_desc, None, Some(&mut accum_tex))?;
        let accum_tex = accum_tex.unwrap();

        // Frame pool — free-threaded so no DispatcherQueue required
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            item_size,
        )?;

        let session = frame_pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(true)?;
        session.SetIsBorderRequired(false)?;
        session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportAndRender)?;

        // Post to the window thread whenever a frame arrives.
        // HWND is stored as usize so the closure is Send.
        let hwnd_bits = hwnd.0 as usize;
        frame_pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            let h = HWND(hwnd_bits as *mut _);
            let _ = PostMessageW(Some(h), WM_FRAME_ARRIVED, WPARAM(0), LPARAM(0));
            Ok(())
        }))?;

        session.StartCapture()?;

        let state = Box::new(AppState {
            d3d_context,
            swapchain,
            frame_pool,
            accum_tex,
            dirty_rects: false,
            hidden_from_capture: false,
            always_on_top: false,
            held_frame: None,
            _session: session,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

        // Ctrl+B toggles the dirty-rect border overlay.
        let haccel = CreateAcceleratorTableW(&[
            ACCEL {
                fVirt: FVIRTKEY | FCONTROL,
                key: b'B' as u16,
                cmd: CMD_TOGGLE_DIRTY_RECTS,
            },
            ACCEL {
                fVirt: FVIRTKEY | FCONTROL,
                key: b'H' as u16,
                cmd: CMD_TOGGLE_HIDE,
            },
            ACCEL {
                fVirt: FVIRTKEY | FCONTROL,
                key: b'A' as u16,
                cmd: CMD_TOGGLE_AOT,
            },
        ])?;

        let _ = ShowWindow(hwnd, SW_SHOW);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if TranslateAcceleratorW(hwnd, haccel, &msg) == 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        let _ = DestroyAcceleratorTable(haccel);
        RoUninitialize();
        Ok(())
    }
}
