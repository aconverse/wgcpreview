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

struct AppState {
    d3d_context: ID3D11DeviceContext,
    swapchain: IDXGISwapChain1,
    frame_pool: Direct3D11CaptureFramePool,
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
                    let state = &*state_ptr;
                    if let Ok(frame) = state.frame_pool.TryGetNextFrame() {
                        let _ = present_frame(state, &frame);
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

unsafe fn present_frame(state: &AppState, frame: &Direct3D11CaptureFrame) -> Result<()> {
    unsafe {
        println![
            "regions {:?}",
            frame.DirtyRegions().map(|x| collect_regions(x))
        ];
        let surface = frame.Surface()?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
        let frame_tex: ID3D11Texture2D = access.GetInterface()?;
        let back_buf: ID3D11Texture2D = state.swapchain.GetBuffer(0)?;
        state.d3d_context.CopyResource(&back_buf, &frame_tex);
        state.swapchain.Present(0, DXGI_PRESENT(0)).ok()
    }
}

fn main() -> Result<()> {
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
        let win_w = (mon_w / 2) as i32;
        let win_h = (mon_h / 2) as i32;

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
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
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
            Width: mon_w,
            Height: mon_h,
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

        // WGC capture item for the primary monitor
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = interop.CreateForMonitor(hmon)?;
        let item_size = item.Size()?;

        // Frame pool — free-threaded so no DispatcherQueue required
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            5,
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
            _session: session,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

        let _ = ShowWindow(hwnd, SW_SHOW);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        RoUninitialize();
        Ok(())
    }
}
