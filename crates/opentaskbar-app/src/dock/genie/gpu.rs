use super::DockEdge;
use std::sync::{Mutex, MutexGuard};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, Fxc::D3DCompile, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::{Common::*, *};
use windows::Win32::System::WinRT::{
    Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
    Graphics::Capture::IGraphicsCaptureItemInterop,
};
use windows::core::{Error, Interface, PCSTR, Result, factory, s, w};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, LWA_ALPHA, SW_SHOWNOACTIVATE, SetLayeredWindowAttributes,
    ShowWindow, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const SHADER: &str = include_str!("../genie.hlsl");

fn missing<T>(value: Option<T>) -> Result<T> {
    value.ok_or_else(|| Error::from_hresult(windows::Win32::Foundation::E_POINTER))
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut blob = None;
    let mut diagnostic = None;
    // SAFETY: source is a static UTF-8 buffer, both names are terminated and the out slot is live.
    let compiled = unsafe {
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            s!("genie.hlsl"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &raw mut blob,
            Some(&raw mut diagnostic),
        )
    };
    if let Err(error) = compiled {
        if let Some(diagnostic) = diagnostic {
            let message = String::from_utf8_lossy(bytecode(&diagnostic));
            return Err(Error::new(error.code(), message.trim_end_matches('\0')));
        }
        return Err(error);
    }
    missing(blob)
}

fn bytecode(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: a successful compiler result owns the bytecode for the lifetime of the blob.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

pub(super) struct Gpu {
    device: ID3D11Device,
    context: Mutex<ID3D11DeviceContext>,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
}

impl Gpu {
    pub(super) fn new() -> Result<Self> {
        let mut device = None;
        let mut context = None;
        // SAFETY: both out slots are live, and the default hardware adapter is selected.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )?;
        }
        let device = missing(device)?;
        let mut vertex = None;
        let mut pixel = None;
        let vs = compile(s!("vertex"), s!("vs_4_0"))?;
        let ps = compile(s!("pixel"), s!("ps_4_0"))?;
        // SAFETY: both bytecode blobs and output slots live for the duration of these calls.
        unsafe {
            device.CreateVertexShader(bytecode(&vs), None, Some(&raw mut vertex))?;
            device.CreatePixelShader(bytecode(&ps), None, Some(&raw mut pixel))?;
        }
        Ok(Self {
            device,
            context: Mutex::new(missing(context)?),
            vertex: missing(vertex)?,
            pixel: missing(pixel)?,
        })
    }

    fn context(&self) -> Result<MutexGuard<'_, ID3D11DeviceContext>> {
        // Capture and drawing use the same immediate context from different threads.
        self.context
            .lock()
            .map_err(|_| Error::from_hresult(windows::Win32::Foundation::E_FAIL))
    }
}

pub(super) struct Capture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
}

impl Capture {
    pub(super) fn start(gpu: &Gpu, hwnd: HWND) -> Result<Self> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let dxgi: IDXGIDevice = gpu.device.cast()?;
        // SAFETY: hwnd is revalidated by the caller, and dxgi is a live device on this thread.
        let (item, device): (GraphicsCaptureItem, IDirect3DDevice) = unsafe {
            (
                interop.CreateForWindow(hwnd)?,
                CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?,
            )
        };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            item.Size()?,
        )?;
        let capture = Self {
            session: pool.CreateCaptureSession(&item)?,
            pool,
        };
        capture.session.SetIsCursorCaptureEnabled(false)?;
        capture.session.StartCapture()?;
        Ok(capture)
    }

    pub(super) fn snapshot(&self, gpu: &Gpu) -> Result<Option<Snapshot>> {
        let frame = match self.pool.TryGetNextFrame() {
            Ok(frame) => frame,
            // A successful null ABI result becomes Error::empty() (S_OK) in windows-core.
            Err(error) if error.code() == windows::Win32::Foundation::S_OK => return Ok(None),
            Err(error) => return Err(error),
        };
        let size = frame.ContentSize()?;
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: the frame remains checked out throughout the GPU copy, and both textures
        // belong to the same device. The copy box is checked against the source description.
        unsafe {
            let source: ID3D11Texture2D = access.GetInterface()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            source.GetDesc(&raw mut desc);
            if size.Width <= 0
                || size.Height <= 0
                || size.Width as u32 > desc.Width
                || size.Height as u32 > desc.Height
            {
                return Ok(None);
            }
            desc.Width = size.Width as u32;
            desc.Height = size.Height as u32;
            desc.BindFlags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
            desc.MiscFlags = 0;
            let mut texture = None;
            gpu.device
                .CreateTexture2D(&raw const desc, None, Some(&raw mut texture))?;
            let texture = missing(texture)?;
            let crop = D3D11_BOX {
                right: desc.Width,
                bottom: desc.Height,
                back: 1,
                ..Default::default()
            };
            gpu.context()?.CopySubresourceRegion(
                &texture,
                0,
                0,
                0,
                0,
                &source,
                0,
                Some(&raw const crop),
            );
            let mut view = None;
            gpu.device
                .CreateShaderResourceView(&texture, None, Some(&raw mut view))?;
            Ok(Some(Snapshot {
                view: missing(view)?,
                size: (size.Width, size.Height),
            }))
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Err(error) = self.session.Close() {
            super::log_error("closing capture session", &error);
        }
        if let Err(error) = self.pool.Close() {
            super::log_error("closing capture frame pool", &error);
        }
    }
}

pub(super) struct Snapshot {
    view: ID3D11ShaderResourceView,
    pub(super) size: (i32, i32),
}

struct OverlayWindow(HWND);

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        // SAFETY: this window was created by and is destroyed on the dock thread.
        unsafe {
            DestroyWindow(self.0.0);
        }
    }
}

pub(super) struct Overlay {
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    _composition: IDCompositionDevice,
    window: OverlayWindow,
    swap_chain: IDXGISwapChain1,
    target_view: ID3D11RenderTargetView,
    sampler: ID3D11SamplerState,
    constants: ID3D11Buffer,
    bounds: RECT,
}

impl Overlay {
    pub(super) fn new(gpu: &Gpu, bounds: RECT) -> Result<Self> {
        let width = (bounds.right - bounds.left) as u32;
        let height = (bounds.bottom - bounds.top) as u32;
        // SAFETY: this method owns the window and all graphics objects on the dock thread.
        // Descriptors and COM output variables remain live for each call.
        unsafe {
            let mut sampler = None;
            let mut constants = None;
            gpu.device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxAnisotropy: 1,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&raw mut sampler),
            )?;
            gpu.device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&raw mut constants),
            )?;
            let dxgi: IDXGIDevice = gpu.device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let swap_chain = factory.CreateSwapChainForComposition(
                &gpu.device,
                &DXGI_SWAP_CHAIN_DESC1 {
                    Width: width,
                    Height: height,
                    Format: FORMAT,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                    ..Default::default()
                },
                None,
            )?;
            let buffer: ID3D11Texture2D = swap_chain.GetBuffer(0)?;
            let mut target_view = None;
            gpu.device
                .CreateRenderTargetView(&buffer, None, Some(&raw mut target_view))?;
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_NOREDIRECTIONBITMAP
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                w!("STATIC").as_ptr(),
                std::ptr::null(),
                WS_POPUP,
                bounds.left,
                bounds.top,
                width as i32,
                height as i32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return Err(Error::from_thread());
            }
            let window = OverlayWindow(HWND(hwnd));
            if SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) == 0 {
                return Err(Error::from_thread());
            }
            let composition: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = composition.CreateTargetForHwnd(window.0, true)?;
            let visual = composition.CreateVisual()?;
            visual.SetContent(&swap_chain)?;
            target.SetRoot(&visual)?;
            composition.Commit()?;
            Ok(Self {
                window,
                swap_chain,
                bounds,
                _target: target,
                _visual: visual,
                _composition: composition,
                target_view: missing(target_view)?,
                sampler: missing(sampler)?,
                constants: missing(constants)?,
            })
        }
    }

    pub(super) fn draw(
        &self,
        gpu: &Gpu,
        snapshot: &Snapshot,
        rect: RECT,
        target: (i32, i32),
        edge: DockEdge,
        progress: f32,
    ) -> Result<bool> {
        let x = |value: i32| (value - self.bounds.left) as f32;
        let y = |value: i32| (value - self.bounds.top) as f32;
        let edge = match edge {
            DockEdge::Bottom => 0.0,
            DockEdge::Left => 1.0,
            DockEdge::Right => 2.0,
        };
        let constants = [
            x(rect.left),
            y(rect.top),
            x(rect.right),
            y(rect.bottom),
            x(target.0),
            y(target.1),
            progress.clamp(0.0, 0.999),
            edge,
        ];
        let context = gpu.context()?;
        // SAFETY: all bound resources share the same D3D11 device, the constant array exactly
        // matches the HLSL buffer, and all descriptor and slice lifetimes cover the calls.
        unsafe {
            context.UpdateSubresource(&self.constants, 0, None, constants.as_ptr().cast(), 0, 0);
            context.OMSetRenderTargets(Some(&[Some(self.target_view.clone())]), None);
            context.ClearRenderTargetView(&self.target_view, &[0.0; 4]);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: x(self.bounds.right),
                Height: y(self.bounds.bottom),
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&gpu.vertex, None);
            context.PSSetShader(&gpu.pixel, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(snapshot.view.clone())]));
            context.Draw(3, 0);
            context.PSSetShaderResources(0, Some(&[None]));
            context.PSSetConstantBuffers(0, Some(&[None]));
            context.PSSetSamplers(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
        }
        drop(context);
        // SAFETY: all commands for this buffer were submitted and the overlay owns the swap chain.
        let status = unsafe { self.swap_chain.Present(1, DXGI_PRESENT_DO_NOT_WAIT) };
        if status == DXGI_ERROR_WAS_STILL_DRAWING {
            return Ok(false);
        }
        status.ok()?;
        Ok(true)
    }

    pub(super) fn show(&self) {
        // SAFETY: the overlay belongs to the current dock thread and never takes focus.
        unsafe {
            ShowWindow(self.window.0.0, SW_SHOWNOACTIVATE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::{
        Foundation::POINT,
        Graphics::{
            Dwm::DwmFlush,
            Gdi::{GetDC, GetPixel, ReleaseDC, UpdateWindow},
        },
        UI::WindowsAndMessaging::{SW_HIDE, WindowFromPoint},
    };

    fn painted_window(bounds: RECT, style: u32) -> Result<OverlayWindow> {
        // SAFETY: STATIC is a system class, and all arguments are immediate values.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("STATIC").as_ptr(),
                std::ptr::null(),
                WS_POPUP | style,
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(Error::from_thread());
        }
        // SAFETY: this test owns the HWND, and explicitly paints the fixture before capture.
        unsafe {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            UpdateWindow(hwnd);
        }
        Ok(OverlayWindow(HWND(hwnd)))
    }

    fn desktop_pixel(point: POINT) -> u32 {
        // SAFETY: this samples a pixel within our test fixtures and releases the borrowed DC.
        unsafe {
            let desktop = std::ptr::null_mut();
            let dc = GetDC(desktop);
            let color = GetPixel(dc, point.x, point.y);
            ReleaseDC(desktop, dc);
            color
        }
    }

    #[test]
    fn genie_shaders_compile() -> Result<()> {
        compile(s!("vertex"), s!("vs_4_0"))?;
        compile(s!("pixel"), s!("ps_4_0"))?;
        Ok(())
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop with a hardware graphics device"]
    fn genie_captures_and_renders_on_windows() -> std::result::Result<(), Box<dyn std::error::Error>>
    {
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                // SAFETY: this balances a successful CoInitializeEx on this thread.
                unsafe { CoUninitialize() };
            }
        }
        // SAFETY: this test initializes and tears down COM on the test thread.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        let _apartment = Apartment;
        const SS_BLACKRECT: u32 = 4;
        const SS_WHITERECT: u32 = 6;
        let rect = RECT {
            left: 80,
            top: 80,
            right: 500,
            bottom: 380,
        };
        let surface = RECT {
            left: 40,
            top: 40,
            right: 540,
            bottom: 420,
        };
        let _background = painted_window(surface, SS_BLACKRECT)?;
        let source = painted_window(rect, SS_WHITERECT)?;
        let setup_start = Instant::now();
        let gpu = Gpu::new()?;
        eprintln!("GPU and shader setup: {:?}", setup_start.elapsed());
        let capture_start = Instant::now();
        let capture = Capture::start(&gpu, source.0)?;
        let snapshot = loop {
            if let Some(frame) = capture.snapshot(&gpu)? {
                break frame;
            }
            assert!(
                capture_start.elapsed() < Duration::from_secs(2),
                "capture took too long"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        drop(capture);
        eprintln!(
            "Capture setup and first frame: {:?}; dimensions: {:?}",
            capture_start.elapsed(),
            snapshot.size
        );
        assert_eq!(
            snapshot.size,
            (rect.right - rect.left, rect.bottom - rect.top)
        );
        let build_start = Instant::now();
        let overlay = Overlay::new(&gpu, surface)?;
        assert!(overlay.draw(
            &gpu,
            &snapshot,
            rect,
            (200, surface.bottom - 1),
            DockEdge::Bottom,
            0.0
        )?);
        eprintln!(
            "Overlay setup and first Present: {:?}",
            build_start.elapsed()
        );
        let point = POINT { x: 120, y: 120 };
        let warped_point = POINT { x: 76, y: 180 };
        let background_color = desktop_pixel(warped_point);
        let source_color = desktop_pixel(point);
        assert_ne!(
            source_color, background_color,
            "test windows must use contrasting colors"
        );
        assert!(source_color <= 0x00FF_FFFF && background_color <= 0x00FF_FFFF);
        // SAFETY: this queries the interactive desktop at a point inside both windows.
        let underneath = unsafe { WindowFromPoint(point) };
        assert!(!underneath.is_null());
        overlay.show();
        // SAFETY: WindowFromPoint returns a borrowed HWND for the same screen position.
        assert_eq!(unsafe { WindowFromPoint(point) }, underneath);
        assert_eq!(desktop_pixel(warped_point), background_color);
        let deadline = Instant::now() + Duration::from_secs(1);
        while desktop_pixel(warped_point) != source_color {
            assert!(
                Instant::now() < deadline,
                "the warped image was not composed on the desktop"
            );
            overlay.draw(
                &gpu,
                &snapshot,
                rect,
                (surface.left, warped_point.y),
                DockEdge::Left,
                0.25,
            )?;
            // SAFETY: this waits for the compositor to present the test frame.
            windows::core::HRESULT(unsafe { DwmFlush() }).ok()?;
        }
        // SAFETY: the capture is finished and the test owns this source window.
        unsafe {
            ShowWindow(source.0.0, SW_HIDE);
        }
        let mouth = POINT {
            x: surface.left + 6,
            y: warped_point.y,
        };
        let beside_mouth = POINT { x: mouth.x, y: 115 };
        let far_corner = POINT { x: 415, y: 108 };
        let target = (surface.left, mouth.y);
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            overlay.draw(&gpu, &snapshot, rect, target, DockEdge::Left, 0.4)?;
            // SAFETY: wait for the test draw before reading pixels from the compositor.
            windows::core::HRESULT(unsafe { DwmFlush() }).ok()?;
            if desktop_pixel(mouth) == source_color
                && desktop_pixel(beside_mouth) == background_color
                && desktop_pixel(far_corner) == source_color
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the window must reach the narrow mouth while its far side remains wide"
            );
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            overlay.draw(&gpu, &snapshot, rect, target, DockEdge::Left, 0.8)?;
            // SAFETY: wait for the test draw before reading pixels from the compositor.
            windows::core::HRESULT(unsafe { DwmFlush() }).ok()?;
            if desktop_pixel(mouth) == source_color && desktop_pixel(far_corner) == background_color
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the far side must follow the window into the stationary mouth"
            );
        }
        for (edge, point) in [
            (DockEdge::Bottom, (200, surface.bottom - 1)),
            (DockEdge::Left, (surface.left, 180)),
            (DockEdge::Right, (surface.right - 1, 180)),
        ] {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !overlay.draw(&gpu, &snapshot, rect, point, edge, 0.5)? {
                assert!(Instant::now() < deadline, "could not present {edge:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(())
    }
}
