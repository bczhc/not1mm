//! Wayland `zwlr_layer_shell_v1` overlay indicator dot (top-right corner).
//!
//! Renders a crisp, anti-aliased red dot on the `Overlay` layer with:
//! - `Anchor::Top | Anchor::Right` positioning and configurable size/margin
//! - `exclusive_zone = -1` (never displaces windows; sits above fullscreen windows)
//! - `keyboard_interactivity = None` (never steals focus)
//! - empty `wl_region` input region (full mouse click-through)
//!
//! Two tiny `wl_shm` buffers (one transparent blank, one pre-rendered red dot at 2x buffer scale)
//! are allocated once at startup. Toggling visibility only swaps the attached buffer + commits,
//! avoiding unmap/remap configure round-trips or compositor animations, with zero CPU usage while
//! idle and lock-free, non-blocking wakeups from the real-time audio thread.

use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};

use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

pub const DEFAULT_DOT_SIZE_PX: u32 = 48;
pub const MIN_DOT_SIZE_PX: u32 = 8;
pub const MAX_DOT_SIZE_PX: u32 = 512;

pub const DEFAULT_DOT_MARGIN_PX: i32 = 24;
pub const MIN_DOT_MARGIN_PX: i32 = 0;
pub const MAX_DOT_MARGIN_PX: i32 = 512;

/// Render at 2x physical resolution and declare `buffer_scale = 2` so edges stay crisp on HiDPI.
const BUFFER_SCALE: u32 = 2;

/// Bright red dot color (RGB).
const DOT_COLOR_RGB: (u8, u8, u8) = (255, 32, 32);

struct OverlayInner {
    visible: AtomicBool,
    shutdown: AtomicBool,
    wake_wr: OwnedFd,
}

impl OverlayInner {
    fn wake(&self) {
        let byte: u8 = 1;
        // Non-blocking write to self-pipe; EAGAIN simply means a wakeup is already pending.
        unsafe {
            let _ = libc::write(
                self.wake_wr.as_raw_fd(),
                (&byte as *const u8).cast::<libc::c_void>(),
                1,
            );
        }
    }
}

/// Handle to the background Wayland overlay dot thread.
///
/// Cloning is not needed; wrap in `Arc` if shared between threads. Dropping cleanly destroys
/// the Wayland layer surface and joins the background thread.
pub struct OverlayDot {
    inner: Arc<OverlayInner>,
    thread: Option<JoinHandle<()>>,
}

impl OverlayDot {
    /// Connect to Wayland, bind `zwlr_layer_shell_v1`, and spawn the background overlay thread.
    ///
    /// Returns `Err` if Wayland is unavailable or the compositor does not advertise
    /// `zwlr_layer_shell_v1` (callers can gracefully disable the overlay).
    pub fn spawn(size_px: u32, margin_px: i32) -> Result<Self, String> {
        let size_px = size_px.clamp(MIN_DOT_SIZE_PX, MAX_DOT_SIZE_PX);
        let margin_px = margin_px.clamp(MIN_DOT_MARGIN_PX, MAX_DOT_MARGIN_PX);

        let (wake_rd, wake_wr) = create_wake_pipe()?;
        let inner = Arc::new(OverlayInner {
            visible: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            wake_wr,
        });

        let (ready_tx, ready_rx) = mpsc::channel();
        let inner_bg = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("rig-audio-overlay".into())
            .spawn(move || {
                run_overlay_thread(size_px, margin_px, wake_rd, inner_bg, ready_tx);
            })
            .map_err(|e| format!("failed to spawn overlay thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                inner,
                thread: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err("overlay thread exited before initialization".into())
            }
        }
    }

    /// Update the desired visibility of the red dot.
    ///
    /// Lock-free and zero-syscall when the state has not changed; safe to call directly from
    /// real-time audio callbacks.
    #[inline]
    pub fn set_visible(&self, visible: bool) {
        if self.inner.visible.swap(visible, Ordering::AcqRel) != visible {
            self.inner.wake();
        }
    }
}

impl Drop for OverlayDot {
    fn drop(&mut self) {
        self.inner.visible.store(false, Ordering::Release);
        self.inner.shutdown.store(true, Ordering::Release);
        self.inner.wake();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn create_wake_pipe() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(format!(
            "pipe2 failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((rd, wr))
}

fn drain_pipe(fd: &OwnedFd) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe {
            libc::read(
                fd.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n <= 0 {
            break;
        }
    }
}

/// Create an anonymous shared memory fd holding two ARGB8888 frames back-to-back:
/// `[0..frame_bytes]` = transparent blank, `[frame_bytes..2*frame_bytes]` = anti-aliased red dot.
fn create_dot_shm(phys_size: u32) -> Result<(OwnedFd, usize), String> {
    let pixels = (phys_size as usize) * (phys_size as usize);
    let frame_bytes = pixels * 4;
    let total_bytes = frame_bytes * 2;

    let name = CString::new("rig-audio-overlay").unwrap();
    let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if raw_fd < 0 {
        return Err(format!(
            "memfd_create failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), total_bytes as libc::off_t) };
    if rc != 0 {
        return Err(format!(
            "ftruncate failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let mapped = unsafe {
        libc::mmap(
            ptr::null_mut(),
            total_bytes,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(format!(
            "mmap failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    // Frame 0 is already zero-filled by memfd (fully transparent).
    // Render anti-aliased red dot into frame 1.
    let frame1_ptr = unsafe { mapped.cast::<u32>().add(pixels) };
    let frame1 = unsafe { std::slice::from_raw_parts_mut(frame1_ptr, pixels) };
    render_red_dot(frame1, phys_size, DOT_COLOR_RGB);

    unsafe {
        libc::munmap(mapped, total_bytes);
    }

    Ok((fd, frame_bytes))
}

/// Render an anti-aliased solid circle into premultiplied ARGB8888 pixel slice.
fn render_red_dot(buf: &mut [u32], size: u32, (r, g, b): (u8, u8, u8)) {
    let s = size as usize;
    let center = (size as f32 - 1.0) * 0.5;
    // Leave ~1.5 px margin so anti-aliased edge never clips against the buffer border.
    let radius = (size as f32 * 0.5 - 1.5).max(1.0);
    // Smooth edge width in physical pixels.
    let aa = 1.5f32;

    for y in 0..s {
        let dy = y as f32 - center;
        for x in 0..s {
            let dx = x as f32 - center;
            let dist = dx.hypot(dy);
            let coverage = ((radius + aa * 0.5 - dist) / aa).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                buf[y * s + x] = 0;
                continue;
            }
            let a = (coverage * 255.0).round() as u32;
            // Wayland wl_shm ARGB8888 uses premultiplied alpha.
            let pr = (u32::from(r) * a + 127) / 255;
            let pg = (u32::from(g) * a + 127) / 255;
            let pb = (u32::from(b) * a + 127) / 255;
            buf[y * s + x] = (a << 24) | (pr << 16) | (pg << 8) | pb;
        }
    }
}

struct WaylandState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    configured: bool,
    closed: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    let v = version.min(4);
                    state.compositor = Some(registry.bind(name, v, qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, 1, qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    let v = version.min(4);
                    state.layer_shell = Some(registry.bind(name, v, qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_region::WlRegion, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_region::WlRegion,
        _: wl_region::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer_surface.ack_configure(serial);
                state.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.closed = true;
            }
            _ => {}
        }
    }
}

fn run_overlay_thread(
    size_px: u32,
    margin_px: i32,
    wake_rd: OwnedFd,
    inner: Arc<OverlayInner>,
    ready_tx: mpsc::Sender<Result<(), String>>,
) {
    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("Wayland connect failed: {e}")));
            return;
        }
    };

    let mut event_queue = conn.new_event_queue::<WaylandState>();
    let qh = event_queue.handle();
    let display = conn.display();
    let _registry = display.get_registry(&qh, ());

    let mut state = WaylandState {
        compositor: None,
        shm: None,
        layer_shell: None,
        configured: false,
        closed: false,
    };

    if let Err(e) = event_queue.roundtrip(&mut state) {
        let _ = ready_tx.send(Err(format!("Wayland roundtrip failed: {e}")));
        return;
    }

    let (Some(compositor), Some(shm), Some(layer_shell)) = (
        state.compositor.clone(),
        state.shm.clone(),
        state.layer_shell.clone(),
    ) else {
        let _ = ready_tx.send(Err(
            "Wayland compositor does not support zwlr_layer_shell_v1".into(),
        ));
        return;
    };

    let phys_size = size_px * BUFFER_SCALE;
    let (shm_fd, frame_bytes) = match create_dot_shm(phys_size) {
        Ok(v) => v,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let pool = shm.create_pool(shm_fd.as_fd(), (frame_bytes * 2) as i32, &qh, ());
    let stride = (phys_size * 4) as i32;
    let blank_buf = pool.create_buffer(
        0,
        phys_size as i32,
        phys_size as i32,
        stride,
        wl_shm::Format::Argb8888,
        &qh,
        (),
    );
    let red_buf = pool.create_buffer(
        frame_bytes as i32,
        phys_size as i32,
        phys_size as i32,
        stride,
        wl_shm::Format::Argb8888,
        &qh,
        (),
    );

    let surface = compositor.create_surface(&qh, ());
    // Empty input region -> full mouse click-through.
    let empty_region = compositor.create_region(&qh, ());
    surface.set_input_region(Some(&empty_region));
    empty_region.destroy();
    surface.set_buffer_scale(BUFFER_SCALE as i32);

    let layer_surface = layer_shell.get_layer_surface(
        &surface,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        "rig-audio-dot".to_string(),
        &qh,
        (),
    );
    layer_surface.set_size(size_px, size_px);
    layer_surface.set_anchor(
        zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Right,
    );
    layer_surface.set_margin(margin_px, margin_px, 0, 0);
    layer_surface.set_exclusive_zone(-1);
    layer_surface.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    // Initial empty commit requests the initial Configure event from the compositor.
    surface.commit();

    if let Err(e) = event_queue.roundtrip(&mut state) {
        let _ = ready_tx.send(Err(format!("Wayland configure roundtrip failed: {e}")));
        return;
    }

    let _ = ready_tx.send(Ok(()));

    let mut shown: Option<bool> = None;

    let commit_state = |visible: bool| {
        let buf = if visible { &red_buf } else { &blank_buf };
        surface.attach(Some(buf), 0, 0);
        surface.damage_buffer(0, 0, phys_size as i32, phys_size as i32);
        surface.commit();
    };

    while !inner.shutdown.load(Ordering::Acquire) && !state.closed {
        if state.configured {
            let desired = inner.visible.load(Ordering::Acquire);
            if shown != Some(desired) {
                commit_state(desired);
                shown = Some(desired);
            }
        }

        if event_queue.dispatch_pending(&mut state).is_err() {
            break;
        }
        if conn.flush().is_err() {
            break;
        }

        // Wait for either incoming Wayland events or a visibility/shutdown wakeup on wake_rd.
        if let Some(guard) = conn.prepare_read() {
            let mut pfds = [
                libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_rd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    drop(guard);
                    continue;
                }
                drop(guard);
                break;
            }

            if (pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                drop(guard);
                break;
            }

            if (pfds[0].revents & libc::POLLIN) != 0 {
                if guard.read().is_err() {
                    break;
                }
            } else {
                drop(guard);
            }

            if (pfds[1].revents & libc::POLLIN) != 0 {
                drain_pipe(&wake_rd);
            }
        }
    }

    // Clean teardown: unmap & destroy Wayland objects so the dot disappears immediately.
    surface.attach(None, 0, 0);
    surface.commit();
    layer_surface.destroy();
    surface.destroy();
    red_buf.destroy();
    blank_buf.destroy();
    pool.destroy();
    let _ = conn.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn red_dot_raster_center_opaque_and_corners_transparent() {
        let size = 64u32;
        let mut buf = vec![0u32; (size * size) as usize];
        render_red_dot(&mut buf, size, DOT_COLOR_RGB);

        // Corners must be fully transparent.
        assert_eq!(buf[0], 0);
        assert_eq!(buf[(size - 1) as usize], 0);
        assert_eq!(buf[((size - 1) * size) as usize], 0);
        assert_eq!(buf[(size * size - 1) as usize], 0);

        // Center pixel must be fully opaque red (0xFFFF2020).
        let c = (size / 2) as usize;
        let center_px = buf[c * size as usize + c];
        assert_eq!(center_px >> 24, 0xFF);
        assert_eq!((center_px >> 16) & 0xFF, u32::from(DOT_COLOR_RGB.0));
        assert_eq!((center_px >> 8) & 0xFF, u32::from(DOT_COLOR_RGB.1));
        assert_eq!(center_px & 0xFF, u32::from(DOT_COLOR_RGB.2));
    }
}
