//! Renders mpv's video on a thread of its own, handing the frames to a Rune surface.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use libmpv2::Mpv;
use libmpv2_sys as sys;
use rune::NativeSurface;
use rune::native_surface::{ByteFrame, ColorInfo, Format, PlaneRecycler};

/// Opening the GPU can fail while the window is being set up, so it is tried again.
#[cfg(target_os = "linux")]
const GPU_TRIES: u32 = 5;
#[cfg(target_os = "linux")]
const GPU_RETRY: Duration = Duration::from_millis(200);
/// Renders forced after a change nothing announces, like a file being unloaded.
const SETTLING: u32 = 10;
const SETTLING_WAIT: Duration = Duration::from_millis(50);
/// How long the size asked for has to hold before the frames take it.
const RESIZE_WAIT: Duration = Duration::from_millis(120);
const SMALLEST: u32 = 16;
const LARGEST: u32 = 7680;

static SIGNAL: Mutex<Signal> = Mutex::new(Signal {
    fresh: false,
    stop: false,
});
static WOKEN: Condvar = Condvar::new();

struct Signal {
    fresh: bool,
    stop: bool,
}

fn signal(change: impl FnOnce(&mut Signal)) {
    change(&mut SIGNAL.lock().unwrap_or_else(|e| e.into_inner()));
    WOKEN.notify_all();
}

fn fresh() {
    signal(|signal| signal.fresh = true);
}

#[derive(Default)]
struct Shared {
    settling: AtomicU32,
    /// Width and height in pixels, in the high and low halves.
    size: AtomicU64,
}

pub struct Video {
    pub surface: NativeSurface,
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Video {
    /// `ready` is called on the thread once files can be loaded.
    pub fn new(mpv: &'static Mpv, ready: impl FnOnce() + Send + 'static) -> Self {
        let surface = NativeSurface::new();
        let shared = Arc::new(Shared::default());
        shared.size.store(pack([1280, 720]), Ordering::Relaxed);
        let thread = std::thread::Builder::new()
            .name("video".to_string())
            .spawn({
                let (surface, shared) = (surface.clone(), shared.clone());
                move || run(mpv, &surface, &shared, ready)
            })
            .expect("Failed to start the video thread");
        Self {
            surface,
            shared,
            thread: Mutex::new(Some(thread)),
        }
    }

    /// Draws again even if mpv says nothing changed.
    pub fn settle(&self) {
        self.shared.settling.store(SETTLING, Ordering::Relaxed);
        fresh();
    }

    pub fn resize(&self, width: f32, height: f32) {
        let side = |side: f32| (side.round() as u32).clamp(SMALLEST, LARGEST);
        let size = pack([side(width), side(height)]);
        if self.shared.size.swap(size, Ordering::Relaxed) != size {
            fresh();
        }
    }

    /// Waits for the thread to be done with the GPU, which has to happen before the process exits.
    pub fn shut_down(&self) {
        signal(|signal| signal.stop = true);
        if let Some(thread) = self.thread.lock().ok().and_then(|mut thread| thread.take()) {
            let _ = thread.join();
        }
    }
}

fn pack([width, height]: [u32; 2]) -> u64 {
    (width as u64) << 32 | height as u64
}

fn unpack(size: u64) -> [u32; 2] {
    [(size >> 32) as u32, size as u32]
}

trait Renderer {
    /// Whether mpv has a frame to draw.
    fn update(&mut self) -> bool;
    fn draw(&mut self, size: [u32; 2], id: u64) -> Result<(), String>;
}

fn run(
    mpv: &'static Mpv,
    surface: &NativeSurface,
    shared: &Shared,
    ready: impl FnOnce() + Send + 'static,
) {
    let mut ready = Some(ready);
    let mut frame = 0;
    #[cfg(target_os = "linux")]
    if std::env::var_os("CATHODE_SOFTWARE_VIDEO").is_none() {
        let mut gpu = gpu::Gpu::new(mpv, surface);
        for _ in 1..GPU_TRIES {
            let Err(error) = &gpu else { break };
            crate::log::warning!("cannot draw the video on the GPU yet: {error}");
            std::thread::sleep(GPU_RETRY);
            gpu = gpu::Gpu::new(mpv, surface);
        }
        match gpu {
            Ok(mut renderer) => {
                crate::log::info!("drawing the video on the GPU");
                if let Some(ready) = ready.take() {
                    ready();
                }
                match draw_frames(&mut renderer, shared, &mut frame) {
                    Ok(()) => return,
                    Err(error) => crate::log::error!("the GPU can't draw the video: {error}"),
                }
            }
            Err(error) => crate::log::warning!("cannot draw the video on the GPU: {error}"),
        }
    }
    match Software::new(mpv, surface) {
        Ok(mut renderer) => {
            crate::log::info!("drawing the video on the CPU");
            if let Some(ready) = ready.take() {
                ready();
            }
            if let Err(error) = draw_frames(&mut renderer, shared, &mut frame) {
                crate::log::error!("cannot draw the video: {error}");
            }
        }
        Err(error) => crate::log::error!("cannot draw the video: {error}"),
    }
}

fn draw_frames(
    renderer: &mut impl Renderer,
    shared: &Shared,
    frame: &mut u64,
) -> Result<(), String> {
    let mut size = unpack(shared.size.load(Ordering::Relaxed));
    let mut wanted = size;
    let mut changed = Instant::now();
    loop {
        let settling = shared.settling.load(Ordering::Relaxed) > 0;
        {
            let mut signal = SIGNAL.lock().unwrap_or_else(|e| e.into_inner());
            let wait = if settling {
                Some(SETTLING_WAIT)
            } else if wanted != size {
                Some(RESIZE_WAIT)
            } else {
                None
            };
            while !signal.fresh && !signal.stop {
                match wait {
                    Some(wait) => {
                        let (guard, timeout) = WOKEN
                            .wait_timeout(signal, wait)
                            .unwrap_or_else(|e| e.into_inner());
                        signal = guard;
                        if timeout.timed_out() {
                            break;
                        }
                    }
                    None => signal = WOKEN.wait(signal).unwrap_or_else(|e| e.into_inner()),
                }
            }
            if signal.stop {
                return Ok(());
            }
            signal.fresh = false;
        }

        let latest = unpack(shared.size.load(Ordering::Relaxed));
        if latest != wanted {
            wanted = latest;
            changed = Instant::now();
        }
        let resized = wanted != size && (*frame == 0 || changed.elapsed() >= RESIZE_WAIT);
        if resized {
            size = wanted;
        }
        let new = renderer.update();
        if settling {
            shared.settling.fetch_sub(1, Ordering::Relaxed);
        }
        if new || resized || settling {
            *frame += 1;
            renderer.draw(size, *frame)?;
        }
    }
}

struct Recycler(mpsc::Sender<Vec<u8>>);

impl PlaneRecycler for Recycler {
    fn recycle(&self, [pixels, _]: [Vec<u8>; 2]) {
        let _ = self.0.send(pixels);
    }
}

/// Draws in memory, for where the GPU's can't be shared.
struct Software<'a> {
    context: *mut sys::mpv_render_context,
    surface: &'a NativeSurface,
    recycler: Arc<dyn PlaneRecycler>,
    recycled: mpsc::Receiver<Vec<u8>>,
}

unsafe extern "C" fn woken(_: *mut c_void) {
    fresh();
}

fn parameter(type_: u32, data: *mut c_void) -> sys::mpv_render_param {
    sys::mpv_render_param { type_, data }
}

impl<'a> Software<'a> {
    fn new(mpv: &'static Mpv, surface: &'a NativeSurface) -> Result<Self, String> {
        let mut context = std::ptr::null_mut();
        let mut parameters = [
            parameter(
                sys::mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE,
                c"sw".as_ptr() as *mut c_void,
            ),
            parameter(0, std::ptr::null_mut()),
        ];
        // SAFETY: the parameters end with an empty one and `mpv` is never freed.
        let error = unsafe {
            sys::mpv_render_context_create(&mut context, mpv.ctx.as_ptr(), parameters.as_mut_ptr())
        };
        if error != 0 {
            return Err(format!("mpv error {error}"));
        }
        // SAFETY: the callback uses nothing but statics.
        unsafe {
            sys::mpv_render_context_set_update_callback(context, Some(woken), std::ptr::null_mut())
        };
        let (recycle, recycled) = mpsc::channel();
        Ok(Self {
            context,
            surface,
            recycler: Arc::new(Recycler(recycle)),
            recycled,
        })
    }
}

impl Renderer for Software<'_> {
    fn update(&mut self) -> bool {
        // SAFETY: the context lives as long as `self`.
        let flags = unsafe { sys::mpv_render_context_update(self.context) };
        flags & 1 != 0
    }

    fn draw(&mut self, size: [u32; 2], id: u64) -> Result<(), String> {
        let mut sides = size.map(|side| side as i32);
        let mut stride = size[0] as usize * 4;
        let length = stride * size[1] as usize;
        let mut pixels = self
            .recycled
            .try_iter()
            .find(|pixels| pixels.len() == length)
            .unwrap_or_else(|| vec![0; length]);
        let mut parameters = [
            parameter(
                sys::mpv_render_param_type_MPV_RENDER_PARAM_SW_SIZE,
                sides.as_mut_ptr() as *mut c_void,
            ),
            parameter(
                sys::mpv_render_param_type_MPV_RENDER_PARAM_SW_FORMAT,
                c"bgr0".as_ptr() as *mut c_void,
            ),
            parameter(
                sys::mpv_render_param_type_MPV_RENDER_PARAM_SW_STRIDE,
                &mut stride as *mut usize as *mut c_void,
            ),
            parameter(
                sys::mpv_render_param_type_MPV_RENDER_PARAM_SW_POINTER,
                pixels.as_mut_ptr() as *mut c_void,
            ),
            parameter(0, std::ptr::null_mut()),
        ];
        // SAFETY: `pixels` holds the `stride` times the height that the parameters say.
        let error =
            unsafe { sys::mpv_render_context_render(self.context, parameters.as_mut_ptr()) };
        if error != 0 {
            return Err(format!("mpv error {error}"));
        }
        let frame = ByteFrame {
            width: size[0],
            height: size[1],
            format: Format::Bgrx,
            color: ColorInfo::default(),
            planes: [pixels, Vec::new()],
        };
        self.surface
            .push_bytes_with_recycler(frame, id, self.recycler.clone())
    }
}

impl Drop for Software<'_> {
    fn drop(&mut self) {
        // SAFETY: it was created by `new` and nothing else has it.
        unsafe { sys::mpv_render_context_free(self.context) };
    }
}

#[cfg(target_os = "linux")]
mod gpu {
    use std::ffi::c_void;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    use gbm::{AsRaw, BufferObjectFlags, Modifier};
    use glow::HasContext;
    use khronos_egl as egl;
    use libmpv2::Mpv;
    use libmpv2::render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType};
    use rune::NativeSurface;
    use rune::native_surface::GpuFrame;
    use rune::native_surface::linux::{
        DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_XRGB8888, Dmabuf, DmabufBuffer, DmabufPlane,
        import_formats, import_target,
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

    impl<'a> Gpu<'a> {
        pub fn new(mpv: &'static Mpv, surface: &'a NativeSurface) -> Result<Self, String> {
            let waited = Instant::now();
            while !rune::is_headless()
                && import_target().is_none()
                && waited.elapsed() < TARGET_WAIT
            {
                if super::SIGNAL.lock().is_ok_and(|signal| signal.stop) {
                    return Err("stopped".to_string());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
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

            let mut render = mpv
                .create_render_context(vec![
                    RenderParam::ApiType(RenderParamApiType::OpenGl),
                    RenderParam::InitParams(OpenGLInitParams {
                        get_proc_address: |egl: &&'static Egl, name| address(egl, name),
                        ctx: egl,
                    }),
                ])
                .map_err(|e| e.to_string())?;
            // This must not capture: libmpv2 frees the closure before the context.
            render.set_update_callback(super::fresh);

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
            self.render
                .as_ref()
                .and_then(|render| render.update().ok())
                .is_some_and(|flags| flags & libmpv2::render::mpv_render_update::Frame != 0)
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
            render
                .render::<&'static Egl>(framebuffer, size[0] as i32, size[1] as i32, false)
                .map_err(|e| e.to_string())?;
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
}
