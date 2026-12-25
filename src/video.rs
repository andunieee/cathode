//! Renders mpv's video on a thread of its own, handing the frames to a Rune surface.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use libmpv2::Mpv;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use libmpv2::render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType};
use libmpv2_sys as sys;
use rune::native_surface::{ByteFrame, ColorInfo, Format, PlaneRecycler};
use rune::{NativeSurface, Pixels};

/// Opening the GPU can fail while the window is being set up, so it is tried again.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const GPU_TRIES: u32 = 5;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const GPU_RETRY: Duration = Duration::from_millis(200);
/// Renders forced after a change nothing announces, like a file being unloaded.
const SETTLING: u32 = 10;
const SETTLING_WAIT: Duration = Duration::from_millis(50);
/// How long the size asked for has to hold before the frames take it.
const RESIZE_WAIT: Duration = Duration::from_millis(120);
const SMALLEST: u32 = 16;
const LARGEST: u32 = 7680;

#[cfg(target_os = "linux")]
#[path = "video/linux.rs"]
mod gpu;
#[cfg(target_os = "macos")]
#[path = "video/macos.rs"]
mod gpu;
#[cfg(windows)]
#[path = "video/windows.rs"]
mod gpu;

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
    /// Whether the window is drawn without a GPU, which can't show the surface.
    plain: AtomicBool,
}

pub struct Video {
    pub surface: NativeSurface,
    /// Shows the video instead of the surface in a window drawn without a GPU.
    pub pixels: Pixels,
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Video {
    /// `ready` is called on the thread once files can be loaded.
    pub fn new(mpv: &'static Mpv, ready: impl FnOnce() + Send + 'static) -> Self {
        let surface = NativeSurface::new();
        let pixels = Pixels::new();
        let shared = Arc::new(Shared::default());
        shared.size.store(pack([1280, 720]), Ordering::Relaxed);
        let thread = std::thread::Builder::new()
            .name("video".to_string())
            .spawn({
                let (surface, pixels) = (surface.clone(), pixels.clone());
                let shared = shared.clone();
                move || run(mpv, &surface, &pixels, &shared, ready)
            })
            .expect("Failed to start the video thread");
        Self {
            surface,
            pixels,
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

    pub fn set_plain(&self, plain: bool) {
        if self.shared.plain.swap(plain, Ordering::Relaxed) != plain {
            self.settle();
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
    pixels: &Pixels,
    shared: &Shared,
    ready: impl FnOnce() + Send + 'static,
) {
    let mut ready = Some(ready);
    let mut frame = 0;
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if std::env::var_os("CATHODE_SOFTWARE_VIDEO").is_none() && window_has_gpu(shared) {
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
    match Software::new(mpv, surface, pixels, shared) {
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

#[cfg(target_os = "linux")]
fn window_has_gpu(shared: &Shared) -> bool {
    gpu::wait_for_window() || !shared.plain.load(Ordering::Relaxed)
}

#[cfg(any(target_os = "macos", windows))]
fn window_has_gpu(_: &Shared) -> bool {
    true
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

/// Has mpv draw with the OpenGL context that is current, whose functions `address` finds.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn render_context<F: Fn(&str) -> *mut c_void + 'static>(
    mpv: &'static Mpv,
    address: F,
) -> Result<RenderContext<'static>, String> {
    let mut render = mpv
        .create_render_context(vec![
            RenderParam::ApiType(RenderParamApiType::OpenGl),
            RenderParam::InitParams(OpenGLInitParams {
                get_proc_address: |address: &F, name| address(name),
                ctx: address,
            }),
        ])
        .map_err(|e| e.to_string())?;
    // This must not capture: libmpv2 frees the closure before the context.
    render.set_update_callback(fresh);
    Ok(render)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn has_frame(render: &RenderContext<'static>) -> bool {
    render
        .update()
        .is_ok_and(|flags| flags & libmpv2::render::mpv_render_update::Frame != 0)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn render(
    render: &RenderContext<'static>,
    framebuffer: i32,
    [width, height]: [u32; 2],
) -> Result<(), String> {
    render
        .render::<()>(framebuffer, width as i32, height as i32, false)
        .map_err(|e| e.to_string())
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
    pixels: &'a Pixels,
    shared: &'a Shared,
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
    fn new(
        mpv: &'static Mpv,
        surface: &'a NativeSurface,
        pixels: &'a Pixels,
        shared: &'a Shared,
    ) -> Result<Self, String> {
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
            pixels,
            shared,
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
        let plain = self.shared.plain.load(Ordering::Relaxed);
        let format = if plain { c"rgb0" } else { c"bgr0" };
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
                format.as_ptr() as *mut c_void,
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
        if plain {
            for pixel in pixels.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
            let old = self.pixels.replace(size[0], size[1], pixels);
            self.recycler.recycle([old, Vec::new()]);
            return Ok(());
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
