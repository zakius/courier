// courier (Mask Grimoire Courier): a Messenger client. GTK runs on the main thread; the Go core
// (../core, linked in as a static library) owns the database and the
// connections to Meta, on its own threads. The UI calls it from worker
// threads and gets its events through a channel.
// a release build on Windows opens no console window beside the app
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod mgccore;
mod model;
mod perf;
mod text;

use gtk::{gio, glib, prelude::*};

// Settings that must be in place before any other thread starts: this runs
// as a constructor, ahead of the Go core's (which starts the Go runtime's
// threads before main). The priority puts it before unprioritised ones.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[used]
#[link_section = ".init_array.00101"]
static EARLY: extern "C" fn() = early;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
extern "C" fn early() {
    tune_malloc();
    // GPU drawing with GL: in the blank-window test it held half the GPU
    // memory of the Vulkan renderer
    if std::env::var_os("GSK_RENDERER").is_none() {
        std::env::set_var("GSK_RENDERER", "gl");
    }
}

// Stands in for libEGL's eglTerminate, for GStreamer. On Wayland GTK's video
// player gives GStreamer the window's own EGL display without saying it is
// borrowed (GTK 4.24, gtkgstsink.c), so GStreamer terminates it when a
// player's last frame is freed. Every GL context of the app dies with it:
// the window stops drawing and GDK logs "gdk_gl_context_make_current()
// failed". The display lasts as long as the app, so nothing needs the real
// call; GDK finds its own in libEGL directly.
#[cfg(target_os = "linux")]
#[no_mangle]
pub extern "C" fn eglTerminate(_display: *mut std::ffi::c_void) -> u32 {
    1 // EGL_TRUE
}

// glibc gives every thread its own heap and, as large blocks are freed, starts
// carving decoded pictures out of those heaps: the space they leave is neither
// returned to the system nor reused by another thread. One shared heap, and
// large blocks straight from the kernel, which takes them back when freed. A
// heap a thread made before this runs would stay in use for good.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune_malloc() {
    extern "C" {
        fn mallopt(param: i32, value: i32) -> i32;
    }
    const M_MMAP_THRESHOLD: i32 = -3;
    const M_ARENA_MAX: i32 = -8;
    // SAFETY: mallopt only sets allocator parameters
    unsafe {
        mallopt(M_ARENA_MAX, 1);
        mallopt(M_MMAP_THRESHOLD, 256 << 10);
    }
}

// MGC_OFFLINE set to anything but "" or "0". A value like "true" must not
// connect: offline mode is how a copy of a data dir is opened safely.
pub fn offline_mode() -> bool {
    std::env::var_os("MGC_OFFLINE").is_some_and(|v| !v.is_empty() && v != "0")
}

// Fedora's mingw GStreamer looks for plugins only in the prefix it was built
// for, so the package points it at its own lib\gstreamer-1.0. GDK's EGL path
// leaves the window blank where there is no GPU driver (seen in a VM); without
// it GDK uses WGL, or draws with cairo when WGL can't. Pango's Windows fonts
// can't load a color font on demand, which emoji followed by U+FE0F (❤️)
// need, so text goes through the packaged fontconfig instead.
#[cfg(windows)]
fn windows_env() {
    let root = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.parent()?.to_path_buf()));
    if let (None, Some(root)) = (std::env::var_os("GST_PLUGIN_SYSTEM_PATH"), root) {
        std::env::set_var("GST_PLUGIN_SYSTEM_PATH", root.join("lib").join("gstreamer-1.0"));
    }
    default_env(c"GDK_DISABLE", c"egl");
    default_env(c"PANGOCAIRO_BACKEND", c"fc");
}

// Pango reads PANGOCAIRO_BACKEND with the C library's getenv, which keeps its
// own copy of the environment and never sees std::env::set_var.
#[cfg(windows)]
fn default_env(name: &std::ffi::CStr, value: &std::ffi::CStr) {
    extern "C" {
        fn _putenv_s(name: *const std::ffi::c_char, value: *const std::ffi::c_char) -> i32;
    }
    if std::env::var_os(name.to_str().unwrap()).is_none() {
        unsafe { _putenv_s(name.as_ptr(), value.as_ptr()) };
    }
}

fn main() -> glib::ExitCode {
    #[cfg(windows)]
    windows_env();
    // GTK's own uniqueness hands a second launch to the running window; the
    // core's lock on the data dir backs that up. A run on another data dir
    // (a test copy) is a separate app, so it never raises the real window.
    let other_dir = std::env::var_os("MGC_DATA").is_some() || offline_mode();
    let flags = if other_dir { gio::ApplicationFlags::NON_UNIQUE } else { gio::ApplicationFlags::empty() };
    let app = gtk::Application::builder().application_id("io.github.zakius.courier").flags(flags).build();
    app.connect_activate(app::build);
    app.connect_shutdown(|_| mgccore::stop());
    // Ctrl+C or a stop from systemd still saves the session's cookies
    #[cfg(unix)]
    for signal in [2, 15] {
        let app = app.clone();
        glib_unix::unix_signal_add_local_once(signal, move || app.quit());
    }
    app.run()
}
