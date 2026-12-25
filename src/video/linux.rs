//! Has mpv draw into dmabufs, which Rune shows without copying them.

use std::ffi::c_void;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use gbm::{AsRaw, BufferObjectFlags, Modifier};
use glow::HasContext;
use khronos_egl as egl;
use libmpv2::Mpv;
use libmpv2::render::RenderContext;
use rune::NativeSurface;
use rune::native_surface::GpuFrame;
use rune::native_surface::linux::{
    DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_XRGB8888, Dmabuf, DmabufBuffer, DmabufPlane, import_formats,
    import_target,
};

type Egl = egl::DynamicInstance<egl::EGL1_5>;
type ImageTarget = extern "system" fn(u32, *const c_void);
type DupFence = extern "system" fn(*mut c_void, *mut c_void) -> i32;

/// Rune holds the frame it shows until the next one, so there is one more than that and the
/// one being drawn.
const BUFFERS: usize = 4;
const TARGET_WAIT: Duration = Duration::from_secs(3);
const BUFFER_WAIT: Duration = Duration::from_millis(500);
const PLATFORM_GBM: egl::Enum = 0x31D7;
const LINUX_DMA_BUF: egl::Enum = 0x3270;
const LINUX_DRM_FOURCC: egl::Attrib = 0x3271;
const PLANE0_FD: egl::Attrib = 0x3272;
const PLANE0_MODIFIER: egl::Attrib = 0x3443;
const SYNC_NATIVE_FENCE: egl::Enum = 0x3144;

struct Buffer {
    _object: gbm::BufferObject<()>,
    image: egl::Image,
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
    shared: Arc<DmabufBuffer>,
}

struct Buffers {
    size: [u32; 2],
    all: Vec<Buffer>,
    free: mpsc::Sender<usize>,
    idle: mpsc::Receiver<usize>,
}

pub struct Gpu<'a> {
    // NOTE: the render context has to be dropped while the EGL one is current.
    render: Option<RenderContext<'static>>,
    buffers: Option<Buffers>,
    surface: &'a NativeSurface,
    modifiers: Vec<u64>,
    gl: glow::Context,
    image_target: ImageTarget,
    dup_fence: DupFence,
    egl: &'static Egl,
    display: egl::Display,
    context: egl::Context,
    gbm: gbm::Device<std::fs::File>,
}

fn address(egl: &Egl, name: &str) -> *mut c_void {
    egl.get_proc_address(name)
        .map_or(std::ptr::null_mut(), |function| function as *mut c_void)
}

/// Waits for the window to be on a GPU. False if it still isn't after a while.
pub fn wait_for_window() -> bool {
    let waited = Instant::now();
    while !rune::is_headless() && import_target().is_none() {
        let stopped = super::SIGNAL.lock().is_ok_and(|signal| signal.stop);
        if stopped || waited.elapsed() >= TARGET_WAIT {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

impl<'a> Gpu<'a> {
    pub fn new(mpv: &'static Mpv, surface: &'a NativeSurface) -> Result<Self, String> {
        let node = import_target()
            .and_then(|target| target.render_node)
            .unwrap_or("/dev/dri/renderD128".into());
        let mut modifiers: Vec<u64> = import_formats()
            .into_iter()
            .filter(|(fourcc, _)| *fourcc == DRM_FORMAT_XRGB8888)
            .map(|(_, modifier)| modifier)
            .collect();
        if modifiers.is_empty() {
            modifiers.push(DRM_FORMAT_MOD_LINEAR);
        }
        crate::log::info!("video buffers on {node}, modifiers {modifiers:x?}");

        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&*node)
            .map_err(|e| format!("{node}: {e}"))?;
        let gbm = gbm::Device::new(file).map_err(|e| e.to_string())?;
        // SAFETY: loading the system's EGL library runs nothing of ours.
        let egl: Egl = unsafe { Egl::load_required() }.map_err(|e| e.to_string())?;
        // Everything mpv looks up in it has to outlive mpv.
        let egl: &'static Egl = Box::leak(Box::new(egl));
        // SAFETY: the device outlives the display, both are fields of `Self`.
        let display = unsafe {
            egl.get_platform_display(
                PLATFORM_GBM,
                gbm.as_raw() as *mut c_void,
                &[egl::ATTRIB_NONE],
            )
        }
        .map_err(|e| e.to_string())?;
        egl.initialize(display).map_err(|e| e.to_string())?;
        egl.bind_api(egl::OPENGL_API).map_err(|e| e.to_string())?;
        let config = egl
            .choose_first_config(
                display,
                &[
                    egl::SURFACE_TYPE,
                    0,
                    egl::RENDERABLE_TYPE,
                    egl::OPENGL_BIT,
                    egl::NONE,
                ],
            )
            .map_err(|e| e.to_string())?
            .ok_or("no EGL configuration")?;
        let version = [
            egl::CONTEXT_MAJOR_VERSION,
            3,
            egl::CONTEXT_MINOR_VERSION,
            3,
            egl::NONE,
        ];
        let context = egl
            .create_context(display, config, None, &version)
            .map_err(|e| e.to_string())?;
        egl.make_current(display, None, None, Some(context))
            .map_err(|e| e.to_string())?;

        let (image_target, dup_fence) = (
            address(egl, "glEGLImageTargetTexture2DOES"),
            address(egl, "eglDupNativeFenceFDANDROID"),
        );
        if image_target.is_null() || dup_fence.is_null() {
            return Err("the driver can't share its buffers".to_string());
        }
        // SAFETY: the symbols were looked up by these names, and aren't null.
        let (image_target, dup_fence) = unsafe {
            (
                std::mem::transmute::<*mut c_void, ImageTarget>(image_target),
                std::mem::transmute::<*mut c_void, DupFence>(dup_fence),
            )
        };
        // SAFETY: the context is current on this thread.
        let gl = unsafe {
            glow::Context::from_loader_function(|name| address(egl, name) as *const c_void)
        };

        let render = super::render_context(mpv, |name| address(egl, name))?;

        let mut gpu = Self {
            render: Some(render),
            buffers: None,
            surface,
            modifiers,
            gl,
            image_target,
            dup_fence,
            egl,
            display,
            context,
            gbm,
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

    fn buffer(&self, [width, height]: [u32; 2]) -> Result<Buffer, String> {
        let object = self
            .gbm
            .create_buffer_object_with_modifiers2::<()>(
                width,
                height,
                gbm::Format::Xrgb8888,
                self.modifiers.iter().map(|m| Modifier::from(*m)),
                BufferObjectFlags::RENDERING,
            )
            .map_err(|e| e.to_string())?;
        let modifier: u64 = object.modifier().into();
        let mut attributes: Vec<egl::Attrib> = vec![
            egl::WIDTH as _,
            width as _,
            egl::HEIGHT as _,
            height as _,
            LINUX_DRM_FOURCC,
            DRM_FORMAT_XRGB8888 as _,
        ];
        let mut planes = Vec::new();
        for plane in 0..object.plane_count() {
            let fd: OwnedFd = object
                .fd_for_plane(plane as i32)
                .map_err(|e| e.to_string())?;
            let (offset, stride) = (
                object.offset(plane as i32),
                object.stride_for_plane(plane as i32),
            );
            let plane = plane as usize;
            attributes.extend([
                PLANE0_FD + 3 * plane,
                fd.as_raw_fd() as _,
                PLANE0_FD + 3 * plane + 1,
                offset as _,
                PLANE0_FD + 3 * plane + 2,
                stride as _,
                PLANE0_MODIFIER + 2 * plane,
                (modifier & 0xffff_ffff) as _,
                PLANE0_MODIFIER + 2 * plane + 1,
                (modifier >> 32) as _,
            ]);
            planes.push(DmabufPlane {
                fd,
                offset,
                stride,
                modifier,
            });
        }
        attributes.push(egl::ATTRIB_NONE);
        // SAFETY: this kind of image takes no context and no client buffer.
        let image = unsafe {
            self.egl.create_image(
                self.display,
                egl::Context::from_ptr(egl::NO_CONTEXT),
                LINUX_DMA_BUF,
                egl::ClientBuffer::from_ptr(std::ptr::null_mut()),
                &attributes,
            )
        }
        .map_err(|e| e.to_string())?;
        // SAFETY: the context is current on this thread, the only one `self` is used on.
        let (texture, framebuffer, status) = unsafe {
            let texture = self.gl.create_texture()?;
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            (self.image_target)(glow::TEXTURE_2D, image.as_ptr());
            let framebuffer = self.gl.create_framebuffer()?;
            self.gl
                .bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            self.gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            let status = self.gl.check_framebuffer_status(glow::FRAMEBUFFER);
            (texture, framebuffer, status)
        };
        if status != glow::FRAMEBUFFER_COMPLETE {
            return Err(format!("incomplete framebuffer {status:#x}"));
        }
        let shared = DmabufBuffer::from_planes(planes, [width, height], DRM_FORMAT_XRGB8888)
            .map_err(|e| e.to_string())?;
        Ok(Buffer {
            _object: object,
            image,
            texture,
            framebuffer,
            shared: Arc::new(shared),
        })
    }

    /// The memory itself stays for as long as Rune shows a frame in it.
    fn release(&self, buffers: Buffers) {
        for buffer in buffers.all {
            // SAFETY: as in `buffer`, and nothing draws in these anymore.
            unsafe {
                self.gl.delete_framebuffer(buffer.framebuffer);
                self.gl.delete_texture(buffer.texture);
            }
            let _ = self.egl.destroy_image(self.display, buffer.image);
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
        let framebuffer = buffer.framebuffer.0.get() as i32;
        super::render(render, framebuffer, size)?;
        // SAFETY: the context is current, and the display is the one it was made for.
        let sync = unsafe {
            self.egl
                .create_sync(self.display, SYNC_NATIVE_FENCE, &[egl::ATTRIB_NONE])
        }
        .map_err(|e| e.to_string())?;
        // SAFETY: as above.
        unsafe { self.gl.flush() };
        let fence = (self.dup_fence)(self.display.as_ptr(), sync.as_ptr());
        // SAFETY: nothing waits on it, the descriptor is a duplicate.
        let _ = unsafe { self.egl.destroy_sync(self.display, sync) };
        let mut dmabuf = Dmabuf::new(buffer.shared.clone());
        if fence >= 0 {
            // SAFETY: the descriptor was just made for us.
            dmabuf = dmabuf.acquire_fence(unsafe { OwnedFd::from_raw_fd(fence) });
        } else {
            // SAFETY: as above.
            unsafe { self.gl.finish() };
        }
        let free = buffers.free.clone();
        let frame = GpuFrame::from_dmabuf(dmabuf).on_release(move || {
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
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_context(self.display, self.context);
        let _ = self.egl.terminate(self.display);
    }
}
