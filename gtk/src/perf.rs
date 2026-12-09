// Opt-in latency profiling (MGC_PROFILE=1). Zero overhead when disabled.
use gtk::glib;
use std::cell::RefCell;
use std::sync::OnceLock;

static ENABLED: OnceLock<bool> = OnceLock::new();

pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| std::env::var_os("MGC_PROFILE").is_some_and(|v| !v.is_empty() && v != "0"))
}

#[derive(Default)]
struct SwitchTrace {
    id: u64,
    key: String,
    t0: i64,
    open_us: i64,
    data_us: i64,
    sync_us: i64,
    sync_calls: u32,
    bind_us: i64,
    binds: u32,
    unbinds: u32,
    setups: u32,
    teardowns: u32,
    thread_redraws: u32,
    msgs: usize,
    frames: u32,
    blank_frames: u32,
    first_paint_us: i64,
    frames_to_first: u32,
    settled_us: i64,
    frames_to_settle: u32,
    frame_start_t: i64,
    frame_layout_t: i64,
    layout_passes: u32,
    layout_us: i64,
    paint_us: i64,
    last_vadj: (f64, f64, f64),
    last_items: u32,
    active: bool,
    data_ready: bool,
    emitted: bool,
}

thread_local! {
    static START_US: RefCell<i64> = const { RefCell::new(0) };
    static TRACE: RefCell<SwitchTrace> = RefCell::new(SwitchTrace::default());
    static FLUSH_TIMER: RefCell<Option<glib::SourceId>> = const { RefCell::new(None) };
    static NEXT_ID: RefCell<u64> = const { RefCell::new(0) };
}

pub fn mark_app_start() {
    if !enabled() {
        return;
    }
    START_US.with(|s| *s.borrow_mut() = glib::monotonic_time());
}

pub fn mark_threads_loaded(count: usize) {
    if !enabled() {
        return;
    }
    let dt = START_US.with(|s| glib::monotonic_time() - *s.borrow());
    eprintln!("PROF_THREADS {{\"count\":{count},\"us\":{dt},\"rss_kb\":{}}}", rss_kb());
}

pub fn start_switch(key: &str) {
    if !enabled() {
        return;
    }
    flush();
    let id = NEXT_ID.with(|n| {
        let mut n = n.borrow_mut();
        *n += 1;
        *n
    });
    let t0 = glib::monotonic_time();
    TRACE.with(|t| {
        *t.borrow_mut() = SwitchTrace {
            id,
            key: key.to_string(),
            t0,
            active: true,
            ..Default::default()
        };
    });
    schedule_flush();
}

pub fn end_open() {
    if !enabled() {
        return;
    }
    let now = glib::monotonic_time();
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active {
            t.open_us = now - t.t0;
        }
    });
}

pub fn mark_data_ready(msgs: usize) {
    if !enabled() {
        return;
    }
    let now = glib::monotonic_time();
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active && !t.data_ready {
            t.data_ready = true;
            t.data_us = now - t.t0;
            t.msgs = msgs;
        }
    });
}

pub fn add_sync(us: i64) {
    if !enabled() {
        return;
    }
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active {
            t.sync_us += us;
            t.sync_calls += 1;
        }
    });
}

pub fn add_bind(us: i64) {
    if !enabled() {
        return;
    }
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active {
            t.bind_us += us;
            t.binds += 1;
        }
    });
}

pub fn add_unbind() {
    if !enabled() {
        return;
    }
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active {
            t.unbinds += 1;
        }
    });
}

pub fn add_setup() {
    if !enabled() {
        return;
    }
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active {
            t.setups += 1;
        }
    });
}

pub fn add_teardown() {
    if !enabled() {
        return;
    }
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active {
            t.teardowns += 1;
        }
    });
}

pub fn add_thread_redraw() {
    if !enabled() {
        return;
    }
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active {
            t.thread_redraws += 1;
        }
    });
}

pub fn on_frame_start() {
    if !enabled() {
        return;
    }
    let now = glib::monotonic_time();
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active && t.first_paint_us == 0 {
            t.frame_start_t = now;
            t.frame_layout_t = 0;
            t.layout_passes = 0;
        }
    });
}

pub fn on_frame_layout_done() {
    if !enabled() {
        return;
    }
    let now = glib::monotonic_time();
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active && t.first_paint_us == 0 {
            t.frame_layout_t = now;
            t.layout_passes += 1;
        }
    });
}

pub fn on_after_paint(loaded: bool, vadj: (f64, f64, f64), n_items: u32) {
    if !enabled() {
        return;
    }
    let now = glib::monotonic_time();
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if !t.active {
            return;
        }
        t.frames += 1;
        if !loaded {
            t.blank_frames += 1;
            return;
        }
        let dt = now - t.t0;
        if t.first_paint_us == 0 {
            t.layout_us = if t.frame_start_t > 0 && t.frame_layout_t > t.frame_start_t {
                t.frame_layout_t - t.frame_start_t
            } else {
                0
            };
            t.paint_us = if t.frame_layout_t > 0 && t.frame_layout_t >= t.frame_start_t {
                (now - t.frame_layout_t).max(0)
            } else if t.frame_start_t > 0 {
                (now - t.frame_start_t).max(0)
            } else {
                0
            };
            t.first_paint_us = dt;
            t.frames_to_first = t.frames;
            t.settled_us = dt;
            t.frames_to_settle = t.frames;
            t.last_vadj = vadj;
            t.last_items = n_items;
        } else {
            let changed = (vadj.0 - t.last_vadj.0).abs() > 1.0
                || (vadj.1 - t.last_vadj.1).abs() > 1.0
                || n_items != t.last_items;
            if changed {
                t.settled_us = dt;
                t.frames_to_settle = t.frames;
                t.last_vadj = vadj;
                t.last_items = n_items;
            }
        }
    });
}

fn schedule_flush() {
    FLUSH_TIMER.with(|f| {
        if let Some(id) = f.borrow_mut().take() {
            id.remove();
        }
        let id = glib::timeout_add_local_once(std::time::Duration::from_millis(220), || {
            FLUSH_TIMER.with(|f| {
                f.borrow_mut().take();
            });
            flush();
        });
        *f.borrow_mut() = Some(id);
    });
}

pub fn flush() {
    if !enabled() {
        return;
    }
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.active && !t.emitted {
            t.emitted = true;
            t.active = false;
            eprintln!(
                "PROF_SWITCH {{\"id\":{},\"key\":\"{}\",\"msgs\":{},\"open_us\":{},\"data_us\":{},\"sync_us\":{},\"sync_calls\":{},\"bind_us\":{},\"binds\":{},\"unbinds\":{},\"setups\":{},\"teardowns\":{},\"thread_redraws\":{},\"layout_passes\":{},\"layout_us\":{},\"paint_us\":{},\"cpu_us\":{},\"first_paint_us\":{},\"frames_to_first\":{},\"settled_us\":{},\"frames_to_settle\":{},\"blank_frames\":{},\"vadj_val\":{:.1},\"vadj_upper\":{:.1},\"vadj_page\":{:.1},\"rss_kb\":{}}}",
                t.id, t.key, t.msgs, t.open_us, t.data_us, t.sync_us, t.sync_calls,
                t.bind_us, t.binds, t.unbinds, t.setups, t.teardowns, t.thread_redraws,
                t.layout_passes, t.layout_us, t.paint_us, t.open_us + t.layout_us + t.paint_us,
                t.first_paint_us, t.frames_to_first, t.settled_us, t.frames_to_settle,
                t.blank_frames, t.last_vadj.0, t.last_vadj.1, t.last_vadj.2, rss_kb()
            );
        }
    });
}

fn rss_kb() -> u64 {
    let Ok(s) = std::fs::read_to_string("/proc/self/status") else { return 0 };
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
        }
    }
    0
}
