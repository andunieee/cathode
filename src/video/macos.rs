//! Has mpv draw into IOSurfaces, which Rune shows without copying them.

use std::ffi::{CString, c_void};
use std::sync::mpsc;
use std::time::Duration;

use glow::HasContext;
use libmpv2::Mpv;
use libmpv2::render::RenderContext;
use rune::NativeSurface;
use rune::native_surface::macos::PixelBuffer;
use rune::native_surface::{ColorInfo, GpuFrame};
use rune_objc::cf::{CFDictionary, CFNumber, CfRef};
use rune_objc::io_surface::{
    IOSurface, kIOSurfaceBytesPerElement, kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};

/// Rune holds the frame it shows until the next one, so there is one more than that and the one
/// being drawn.
const BUFFERS: usize = 4;
const BUFFER_WAIT: Duration = Duration::from_millis(500);
const OPENGL: &str = "/System/Library/Frameworks/OpenGL.framework/OpenGL";
const BGRA: i32 = i32::from_be_bytes(*b"BGRA");

const ACCELERATED: i32 = 73;
const ALLOW_OFFLINE_RENDERERS: i32 = 96;
const OPENGL_PROFILE: i32 = 99;
const SUPPORTS_GRAPHICS_SWITCHING: i32 = 101;
const VERSION_4_1: i32 = 0x4100;

type CglContext = *mut c_void;
type CglPixelFormat = *mut c_void;

#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn CGLChoosePixelFormat(
        attributes: *const i32,
        format: *mut CglPixelFormat,
        screens: *mut i32,
    ) -> i32;
    fn CGLDestroyPixelFormat(format: CglPixelFormat) -> i32;
    fn CGLCreateContext(format: CglPixelFormat, share: CglContext, context: *mut CglContext)
    -> i32;
    fn CGLDestroyContext(context: CglContext) -> i32;
    fn CGLSetCurrentContext(context: CglContext) -> i32;
    fn CGLTexImageIOSurface2D(
        context: CglContext,
        target: u32,
        internal_format: u32,
        width: i32,
        height: i32,
        format: u32,
        type_: u32,
        surface: *const c_void,
        plane: u32,
    ) -> i32;
}

/// An OpenGL context, current on the thread it was made on for as long as it lives.
struct Current(CglContext);

impl Current {
    fn new() -> Result<Self, String> {
        // The second one is for virtual machines.
        let choices: [&[i32]; 2] = [
            &[
                OPENGL_PROFILE,
                VERSION_4_1,
                ACCELERATED,
                ALLOW_OFFLINE_RENDERERS,
                SUPPORTS_GRAPHICS_SWITCHING,
                0,
            ],
            &[OPENGL_PROFILE, VERSION_4_1, 0],
        ];
        let mut failure = "no OpenGL".to_string();
        for attributes in choices {
            let (mut format, mut screens) = (std::ptr::null_mut(), 0);
            // SAFETY: the attributes end with a zero, and the rest is ours to write to.
            let error =
                unsafe { CGLChoosePixelFormat(attributes.as_ptr(), &mut format, &mut screens) };
            if error != 0 || format.is_null() {
                failure = format!("no OpenGL pixel format: CGL error {error}");
                continue;
            }
            let mut context = std::ptr::null_mut();
            // SAFETY: the format was just made, and it isn't used after this.
            let error = unsafe {
                let error = CGLCreateContext(format, std::ptr::null_mut(), &mut context);
                CGLDestroyPixelFormat(format);
                error
            };
            if error != 0 || context.is_null() {
                failure = format!("no OpenGL context: CGL error {error}");
                continue;
            }
            let current = Self(context);
            // SAFETY: the context was just made.
            let error = unsafe { CGLSetCurrentContext(context) };
            if error == 0 {
                return Ok(current);
            }
            failure = format!("can't use the OpenGL context: CGL error {error}");
        }
        Err(failure)
    }
}

impl Drop for Current {
    fn drop(&mut self) {
        // SAFETY: it is only used by the thread it is dropped on.
        unsafe {
            CGLSetCurrentContext(std::ptr::null_mut());
            CGLDestroyContext(self.0);
        }
    }
}

struct Buffer {
    memory: CfRef<IOSurface>,
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
}

struct Buffers {
    size: [u32; 2],
    all: Vec<Buffer>,
    free: mpsc::Sender<usize>,
    idle: mpsc::Receiver<usize>,
}

pub struct Gpu<'a> {
    // NOTE: the render context has to be dropped while the OpenGL one is current.
    render: Option<RenderContext<'static>>,
    buffers: Option<Buffers>,
    surface: &'a NativeSurface,
    gl: glow::Context,
    current: Current,
}

fn memory([width, height]: [u32; 2]) -> Result<CfRef<IOSurface>, String> {
    let values = [width as i32, height as i32, 4, BGRA].map(CFNumber::from_i32);
    // SAFETY: these are constants of the system.
    let keys = unsafe {
        [
            kIOSurfaceWidth,
            kIOSurfaceHeight,
            kIOSurfaceBytesPerElement,
            kIOSurfacePixelFormat,
        ]
    }
    .map(|key| key.cast::<c_void>());
    let values = values
        .each_ref()
        .map(|value| std::ptr::from_ref::<CFNumber>(value).cast::<c_void>());
    // SAFETY: the keys and values are live objects, which the dictionary retains.
    unsafe {
        let properties = CFDictionary::from_pairs(&keys, &values);
        IOSurface::create(&properties)
    }
    .ok_or_else(|| format!("can't make a {width}x{height} IOSurface"))
}

impl<'a> Gpu<'a> {
    pub fn new(mpv: &'static Mpv, surface: &'a NativeSurface) -> Result<Self, String> {
        let current = Current::new()?;
        let path = CString::new(OPENGL).map_err(|e| e.to_string())?;
        // SAFETY: the framework is linked already, this only finds it.
        let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY) } as usize;
        if library == 0 {
            return Err("can't open the OpenGL framework".to_string());
        }
        let address = move |name: &str| {
            CString::new(name).map_or(std::ptr::null_mut(), |name| {
                // SAFETY: the library is never closed.
                unsafe { libc::dlsym(library as *mut c_void, name.as_ptr()) }
            })
        };
        // SAFETY: the context is current on this thread.
        let gl = unsafe { glow::Context::from_loader_function(|name| address(name).cast_const()) };
        let render = super::render_context(mpv, address)?;
        let mut gpu = Self {
            render: Some(render),
            buffers: None,
            surface,
            gl,
            current,
        };
        // Finds out now, before a file is loaded, whether this works at all.
        gpu.buffers = Some(gpu.allocate([64, 64])?);
        Ok(gpu)
    }

    fn allocate(&self, size: [u32; 2]) -> Result<Buffers, String> {
        let (free, idle) = mpsc::channel();
        let mut buffers = Buffers {
            size,
            all: Vec::new(),
            free,
            idle,
        };
        for index in 0..BUFFERS {
            match self.buffer(size) {
                Ok(buffer) => buffers.all.push(buffer),
                Err(error) => {
                    self.release(buffers);
                    return Err(error);
                }
            }
            let _ = buffers.free.send(index);
        }
        Ok(buffers)
    }

    fn buffer(&self, size: [u32; 2]) -> Result<Buffer, String> {
        let memory = memory(size)?;
        // SAFETY: the context is current on this thread, the only one `self` is used on.
        unsafe {
            let texture = self.gl.create_texture()?;
            self.gl.bind_texture(glow::TEXTURE_RECTANGLE, Some(texture));
            let error = CGLTexImageIOSurface2D(
                self.current.0,
                glow::TEXTURE_RECTANGLE,
                glow::RGBA8,
                size[0] as i32,
                size[1] as i32,
                glow::BGRA,
                glow::UNSIGNED_INT_8_8_8_8_REV,
                std::ptr::from_ref::<IOSurface>(&memory).cast(),
                0,
            );
            if error != 0 {
                self.gl.delete_texture(texture);
                return Err(format!("can't draw in an IOSurface: CGL error {error}"));
            }
            let framebuffer = self.gl.create_framebuffer()?;
            self.gl
                .bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            self.gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_RECTANGLE,
                Some(texture),
                0,
            );
            let status = self.gl.check_framebuffer_status(glow::FRAMEBUFFER);
            if status != glow::FRAMEBUFFER_COMPLETE {
                self.gl.delete_framebuffer(framebuffer);
                self.gl.delete_texture(texture);
                return Err(format!("incomplete framebuffer {status:#x}"));
            }
            Ok(Buffer {
                memory,
                texture,
                framebuffer,
            })
        }
    }

    /// The memory itself stays for as long as Rune shows a frame in it.
    fn release(&self, buffers: Buffers) {
        for buffer in buffers.all {
            // SAFETY: as in `buffer`, and nothing draws in these anymore.
            unsafe {
                self.gl.delete_framebuffer(buffer.framebuffer);
                self.gl.delete_texture(buffer.texture);
            }
        }
    }
}

impl super::Renderer for Gpu<'_> {
    fn update(&mut self) -> bool {
        self.render.as_ref().is_some_and(super::has_frame)
    }

    fn draw(&mut self, size: [u32; 2], id: u64) -> Result<(), String> {
        if self.buffers.as_ref().is_none_or(|b| b.size != size) {
            let fresh = self.allocate(size)?;
            if let Some(old) = self.buffers.replace(fresh) {
                self.release(old);
            }
        }
        let (Some(buffers), Some(render)) = (&self.buffers, &self.render) else {
            return Ok(());
        };
        // A window that is hidden shows nothing new, so it gives nothing back either.
        let Ok(index) = buffers.idle.recv_timeout(BUFFER_WAIT) else {
            return Ok(());
        };
        let buffer = &buffers.all[index];
        super::render(render, buffer.framebuffer.0.get() as i32, size)?;
        // SAFETY: the context is current. Rune reads the frame from Metal, which doesn't wait for
        // OpenGL, so it has to be done by then.
        unsafe { self.gl.finish() };
        let free = buffers.free.clone();
        let frame = PixelBuffer::from_io_surface(&buffer.memory, ColorInfo::default())?;
        let frame = GpuFrame::from(frame).on_release(move || {
            let _ = free.send(index);
        });
        self.surface.push_gpu_frame(frame, id)
    }
}

impl Drop for Gpu<'_> {
    fn drop(&mut self) {
        self.surface.clear();
        drop(self.render.take());
        if let Some(buffers) = self.buffers.take() {
            self.release(buffers);
        }
    }
}
