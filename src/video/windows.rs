//! Has mpv draw with OpenGL into a Direct3D texture, which is then copied to one Rune can read.

use std::ffi::{CString, c_void};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use glow::HasContext;
use libmpv2::Mpv;
use libmpv2::render::RenderContext;
use rune::NativeSurface;
use rune::native_surface::GpuFrame;
use rune::native_surface::windows::{
    D3d11FrameBridge, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, adapter_luid,
};
use rune_win_com::{
    CreateDXGIFactory1, D3D_DRIVER_TYPE_UNKNOWN, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_SAMPLE_DESC, DxWrapper, IDXGIAdapter, IDXGIFactory4,
};
use rune_win32::Win32::Foundation::LUID;
use windows_sys::Win32::Foundation::{HMODULE, HWND};
use windows_sys::Win32::Graphics::Gdi::{GetDC, HDC, ReleaseDC};
use windows_sys::Win32::Graphics::OpenGL::{
    ChoosePixelFormat, HGLRC, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_SUPPORT_OPENGL,
    PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR, SetPixelFormat, wglCreateContext, wglDeleteContext,
    wglGetProcAddress, wglMakeCurrent,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_OWNDC, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
    PostThreadMessageW, RegisterClassW, WM_QUIT, WNDCLASSW, WS_POPUP,
};
use windows_sys::w;

const TARGET_WAIT: Duration = Duration::from_secs(3);
const WRITE_DISCARD: u32 = 2;

type Handle = *mut c_void;
type OpenDevice = unsafe extern "system" fn(device: *mut c_void) -> Handle;
type CloseDevice = unsafe extern "system" fn(device: Handle) -> i32;
type RegisterObject = unsafe extern "system" fn(
    device: Handle,
    object: *mut c_void,
    name: u32,
    type_: u32,
    access: u32,
) -> Handle;
type UnregisterObject = unsafe extern "system" fn(device: Handle, object: Handle) -> i32;
type LockObjects =
    unsafe extern "system" fn(device: Handle, count: i32, objects: *mut Handle) -> i32;

fn failure(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

/// A window nobody sees, which OpenGL needs one of. It gets a thread to answer its messages.
struct Window {
    handle: HWND,
    thread: u32,
}

impl Window {
    fn new() -> Result<Self, String> {
        let (made, window) = mpsc::channel();
        std::thread::Builder::new()
            .name("video window".to_string())
            .spawn(move || {
                // SAFETY: the class and the window belong to this thread, and the strings are
                // constants.
                unsafe {
                    let instance = GetModuleHandleW(std::ptr::null());
                    let class = WNDCLASSW {
                        style: CS_OWNDC,
                        lpfnWndProc: Some(DefWindowProcW),
                        hInstance: instance,
                        lpszClassName: w!("CathodeVideo"),
                        ..std::mem::zeroed()
                    };
                    // It fails when it is there from before, which is fine.
                    RegisterClassW(&class);
                    let handle = CreateWindowExW(
                        0,
                        w!("CathodeVideo"),
                        w!(""),
                        WS_POPUP,
                        0,
                        0,
                        1,
                        1,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        instance,
                        std::ptr::null(),
                    );
                    if handle.is_null() {
                        let _ = made.send(Err(failure("can't make a window")));
                        return;
                    }
                    let _ = made.send(Ok((handle as usize, GetCurrentThreadId())));
                    let mut message: MSG = std::mem::zeroed();
                    while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                        DispatchMessageW(&message);
                    }
                    DestroyWindow(handle);
                }
            })
            .map_err(|e| e.to_string())?;
        let (handle, thread) = window.recv().map_err(|e| e.to_string())??;
        Ok(Self {
            handle: handle as HWND,
            thread,
        })
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the thread runs until it gets this.
        unsafe { PostThreadMessageW(self.thread, WM_QUIT, 0, 0) };
    }
}

/// An OpenGL context, current on the thread it was made on for as long as it lives.
struct Current {
    context: HGLRC,
    dc: HDC,
    window: Window,
}

impl Current {
    fn new() -> Result<Self, String> {
        let window = Window::new()?;
        // SAFETY: the window lives as long as `Self`.
        let dc = unsafe { GetDC(window.handle) };
        if dc.is_null() {
            return Err(failure("no device context"));
        }
        let mut current = Self {
            context: std::ptr::null_mut(),
            dc,
            window,
        };
        let format = PIXELFORMATDESCRIPTOR {
            nSize: size_of::<PIXELFORMATDESCRIPTOR>() as u16,
            nVersion: 1,
            dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
            iPixelType: PFD_TYPE_RGBA,
            cColorBits: 32,
            // SAFETY: zeros are valid for the rest of it.
            ..unsafe { std::mem::zeroed() }
        };
        // SAFETY: the device context is that of our own window.
        unsafe {
            let chosen = ChoosePixelFormat(dc, &format);
            if chosen == 0 || SetPixelFormat(dc, chosen, &format) == 0 {
                return Err(failure("no OpenGL pixel format"));
            }
            current.context = wglCreateContext(dc);
            if current.context.is_null() || wglMakeCurrent(dc, current.context) == 0 {
                return Err(failure("no OpenGL context"));
            }
        }
        Ok(current)
    }
}

impl Drop for Current {
    fn drop(&mut self) {
        // SAFETY: it is only used by the thread it is dropped on.
        unsafe {
            if !self.context.is_null() {
                wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
                wglDeleteContext(self.context);
            }
            ReleaseDC(self.window.handle, self.dc);
        }
    }
}

fn address(library: usize, name: &str) -> *mut c_void {
    let Ok(name) = CString::new(name) else {
        return std::ptr::null_mut();
    };
    // SAFETY: an OpenGL context is current, and its library is never unloaded.
    unsafe {
        let extension = wglGetProcAddress(name.as_ptr().cast());
        let found = extension.map_or(0, |function| function as usize as isize);
        // Some drivers have these for what they don't know.
        if !matches!(found, -1..=3) {
            return found as *mut c_void;
        }
        GetProcAddress(library as HMODULE, name.as_ptr().cast())
            .map_or(std::ptr::null_mut(), |function| function as *mut c_void)
    }
}

/// The functions of `WGL_NV_DX_interop2`, which all the drivers have.
struct Interop {
    device: Handle,
    close: CloseDevice,
    register: RegisterObject,
    unregister: UnregisterObject,
    lock: LockObjects,
    unlock: LockObjects,
}

impl Interop {
    fn new(library: usize, device: &ID3D11Device) -> Result<Self, String> {
        let find = |name| match address(library, name) {
            function if function.is_null() => {
                Err(format!("the driver can't share its textures: no {name}"))
            }
            function => Ok(function),
        };
        // SAFETY: the types are those of the functions of these names.
        unsafe {
            let open: OpenDevice = std::mem::transmute(find("wglDXOpenDeviceNV")?);
            let mut interop = Self {
                device: std::ptr::null_mut(),
                close: std::mem::transmute::<*mut c_void, CloseDevice>(find("wglDXCloseDeviceNV")?),
                register: std::mem::transmute::<*mut c_void, RegisterObject>(find(
                    "wglDXRegisterObjectNV",
                )?),
                unregister: std::mem::transmute::<*mut c_void, UnregisterObject>(find(
                    "wglDXUnregisterObjectNV",
                )?),
                lock: std::mem::transmute::<*mut c_void, LockObjects>(find("wglDXLockObjectsNV")?),
                unlock: std::mem::transmute::<*mut c_void, LockObjects>(find(
                    "wglDXUnlockObjectsNV",
                )?),
            };
            interop.device = open(device.as_raw());
            if interop.device.is_null() {
                return Err(failure("OpenGL can't use the Direct3D device"));
            }
            Ok(interop)
        }
    }
}

impl Drop for Interop {
    fn drop(&mut self) {
        if !self.device.is_null() {
            // SAFETY: everything registered with it is gone by now.
            unsafe { (self.close)(self.device) };
        }
    }
}

struct Target {
    size: [u32; 2],
    memory: ID3D11Texture2D,
    object: Handle,
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
}

pub struct Gpu<'a> {
    // NOTE: the order matters, everything here needs what comes after it.
    render: Option<RenderContext<'static>>,
    target: Option<Target>,
    surface: &'a NativeSurface,
    bridge: D3d11FrameBridge,
    interop: Interop,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    gl: glow::Context,
    _current: Current,
}

/// A device on the graphics card Rune draws with, the only one it can read textures of.
fn device((high, low): (i32, u32)) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let luid = LUID {
        LowPart: low,
        HighPart: high,
    };
    let (mut device, mut context) = (None, None);
    // SAFETY: all that is passed is valid until the calls are done.
    unsafe {
        let factory: IDXGIFactory4 =
            CreateDXGIFactory1().map_err(|e| format!("no DXGI factory: {e}"))?;
        let adapter: IDXGIAdapter = factory
            .EnumAdapterByLuid(luid)
            .map_err(|e| format!("can't find the graphics card: {e}"))?;
        D3D11CreateDevice(
            Some(&adapter),
            D3D_DRIVER_TYPE_UNKNOWN,
            std::ptr::null_mut(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| format!("no Direct3D device: {e}"))?;
    }
    device.zip(context).ok_or("no Direct3D device".to_string())
}

impl<'a> Gpu<'a> {
    pub fn new(mpv: &'static Mpv, surface: &'a NativeSurface) -> Result<Self, String> {
        let waited = Instant::now();
        let luid = loop {
            if let Some(luid) = adapter_luid() {
                break luid;
            }
            if super::SIGNAL.lock().is_ok_and(|signal| signal.stop) {
                return Err("stopped".to_string());
            }
            if rune::is_headless() || waited.elapsed() >= TARGET_WAIT {
                return Err("Rune isn't drawing with Direct3D".to_string());
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let current = Current::new()?;
        // SAFETY: loading the system's library runs nothing of ours.
        let library = unsafe { LoadLibraryW(w!("opengl32.dll")) } as usize;
        let (device, context) = device(luid)?;
        let interop = Interop::new(library, &device)?;
        let bridge = D3d11FrameBridge::new(&device)?;
        // SAFETY: the context is current on this thread.
        let gl = unsafe {
            glow::Context::from_loader_function(|name| address(library, name).cast_const())
        };
        let render = super::render_context(mpv, move |name| address(library, name))?;
        let mut gpu = Self {
            render: Some(render),
            target: None,
            surface,
            bridge,
            interop,
            context,
            device,
            gl,
            _current: current,
        };
        // Finds out now, before a file is loaded, whether this works at all.
        gpu.target = Some(gpu.allocate([64, 64])?);
        gpu.bridge.import_slice(
            &gpu.context,
            &gpu.target.as_ref().ok_or("no texture")?.memory,
            0,
        )?;
        Ok(gpu)
    }

    fn allocate(&self, size: [u32; 2]) -> Result<Target, String> {
        let description = D3D11_TEXTURE2D_DESC {
            Width: size[0],
            Height: size[1],
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut memory = None;
        // SAFETY: the description and the place for the texture outlive the call.
        unsafe {
            self.device
                .CreateTexture2D(&description, None, Some(&mut memory))
        }
        .map_err(|e| format!("can't make a texture: {e}"))?;
        let memory = memory.ok_or("can't make a texture")?;
        // SAFETY: the context is current on this thread, the only one `self` is used on.
        unsafe {
            let texture = self.gl.create_texture()?;
            let object = (self.interop.register)(
                self.interop.device,
                memory.as_raw(),
                texture.0.get(),
                glow::TEXTURE_2D,
                WRITE_DISCARD,
            );
            if object.is_null() {
                let error = failure("OpenGL can't use the Direct3D texture");
                self.gl.delete_texture(texture);
                return Err(error);
            }
            let target = Target {
                size,
                memory,
                object,
                texture,
                framebuffer: self.gl.create_framebuffer()?,
            };
            let status = self.locked(&target, || {
                self.gl
                    .bind_framebuffer(glow::FRAMEBUFFER, Some(target.framebuffer));
                self.gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(target.texture),
                    0,
                );
                self.gl.check_framebuffer_status(glow::FRAMEBUFFER)
            });
            match status {
                Ok(glow::FRAMEBUFFER_COMPLETE) => Ok(target),
                Ok(status) => {
                    self.release(target);
                    Err(format!("incomplete framebuffer {status:#x}"))
                }
                Err(error) => {
                    self.release(target);
                    Err(error)
                }
            }
        }
    }

    /// Runs `work` while the texture is OpenGL's to draw in.
    fn locked<T>(&self, target: &Target, work: impl FnOnce() -> T) -> Result<T, String> {
        let mut object = target.object;
        // SAFETY: the object is registered with this device.
        if unsafe { (self.interop.lock)(self.interop.device, 1, &mut object) } == 0 {
            return Err(failure("can't lock the texture"));
        }
        let result = work();
        // SAFETY: as above, and it was just locked.
        if unsafe { (self.interop.unlock)(self.interop.device, 1, &mut object) } == 0 {
            return Err(failure("can't unlock the texture"));
        }
        Ok(result)
    }

    fn release(&self, target: Target) {
        // SAFETY: the context is current, and nothing draws in the texture anymore.
        unsafe {
            self.gl.delete_framebuffer(target.framebuffer);
            (self.interop.unregister)(self.interop.device, target.object);
            self.gl.delete_texture(target.texture);
        }
    }
}

impl super::Renderer for Gpu<'_> {
    fn update(&mut self) -> bool {
        self.render.as_ref().is_some_and(super::has_frame)
    }

    fn draw(&mut self, size: [u32; 2], id: u64) -> Result<(), String> {
        if self.target.as_ref().is_none_or(|t| t.size != size) {
            let fresh = self.allocate(size)?;
            if let Some(old) = self.target.replace(fresh) {
                self.release(old);
            }
        }
        let (Some(target), Some(render)) = (&self.target, &self.render) else {
            return Ok(());
        };
        let framebuffer = target.framebuffer.0.get() as i32;
        self.locked(target, || super::render(render, framebuffer, size))??;
        let texture = self.bridge.import_slice(&self.context, &target.memory, 0)?;
        self.surface.push_gpu_frame(GpuFrame::from(texture), id)
    }
}

impl Drop for Gpu<'_> {
    fn drop(&mut self) {
        self.surface.clear();
        drop(self.render.take());
        if let Some(target) = self.target.take() {
            self.release(target);
        }
    }
}
