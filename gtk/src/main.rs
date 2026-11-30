// courier (Mask Grimoire Courier): a Messenger client. GTK runs on the main thread; the Go core
// (../core, linked in as a static library) owns the database and the
// connections to Meta, on its own threads. The UI calls it from worker
// threads and gets its events through a channel.
mod app;
mod mgccore;
mod model;
mod text;

use gtk::{gio, glib, prelude::*};

// Settings that must be in place before any other thread starts: this runs
// as a constructor, ahead of the Go core's (which starts the Go runtime's
// threads before main). The priority puts it before unprioritised ones.
#[cfg(target_env = "gnu")]
#[used]
#[link_section = ".init_array.00101"]
static EARLY: extern "C" fn() = early;

#[cfg(target_env = "gnu")]
extern "C" fn early() {
    tune_malloc();
    // GPU drawing with GL: in the blank-window test it held half the GPU
    // memory of the Vulkan renderer
    if std::env::var_os("GSK_RENDERER").is_none() {
        std::env::set_var("GSK_RENDERER", "gl");
    }
}

// glibc gives every thread its own heap and, as large blocks are freed, starts
// carving decoded pictures out of those heaps: the space they leave is neither
// returned to the system nor reused by another thread. One shared heap, and
// large blocks straight from the kernel, which takes them back when freed. A
// heap a thread made before this runs would stay in use for good.
#[cfg(target_env = "gnu")]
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

fn main() -> glib::ExitCode {
    // GTK's own uniqueness hands a second launch to the running window; the
    // core's lock on the data dir backs that up. A run on another data dir
    // (a test copy) is a separate app, so it never raises the real window.
    let other_dir = std::env::var_os("MGC_DATA").is_some() || offline_mode();
    let flags = if other_dir { gio::ApplicationFlags::NON_UNIQUE } else { gio::ApplicationFlags::empty() };
    let app = gtk::Application::builder().application_id("io.github.zakius.courier").flags(flags).build();
    app.connect_activate(app::build);
    app.connect_shutdown(|_| mgccore::stop());
    // Ctrl+C or a stop from systemd still saves the session's cookies
    for signal in [2, 15] {
        let app = app.clone();
        glib_unix::unix_signal_add_local_once(signal, move || app.quit());
    }
    app.run()
}
