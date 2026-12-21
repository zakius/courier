// Sizes a message bubble's label. GtkLabel breaks its whole text into lines
// again for every width and height GTK asks about, over a dozen of them per
// message, and one of those puts each letter on its own line. A few long
// messages then freeze the window for seconds. This gives the same bubbles
// but breaks the text only a few times.
use gtk::{glib, pango, prelude::*, subclass::prelude::*};
use std::cell::RefCell;

// The least width of a wrapped bubble, so a tight squeeze never gets one letter per line.
const MIN_CHARS: i32 = 20;
// How far from the narrowest fit shrinking may stop, in pixels, as each step
// breaks the whole text again. The bubble hugs its widest line either way; more
// slack only leaves the last line shorter.
const SLACK: i32 = 24;

// What is known about the label's text.
struct Text {
    // The label's own layout and its serial, which change with the text and the font.
    own: pango::Layout,
    serial: u32,
    // a copy to break into lines
    layout: pango::Layout,
    min_width: i32,
    // the size when only the text's own newlines break it
    width: i32,
    height: i32,
    // the lines' widths times their heights
    area: i64,
    // (width offered, width used, height) of each way it was broken into lines
    broken: Vec<(i32, i32, i32)>,
}

impl Text {
    fn new(own: pango::Layout) -> Self {
        let metrics = own.context().metrics(None, None);
        let char_width = metrics.approximate_char_width().max(metrics.approximate_digit_width());
        let layout = own.copy();
        layout.set_width(-1);
        let (width, height) = size(&layout);
        let min_width = width.min(MIN_CHARS * char_width / pango::SCALE);
        let serial = own.serial();
        let area = area(&layout);
        Self { own, serial, layout, min_width, width, height, area, broken: vec![] }
    }

    // The size of the text broken into lines at most `width` wide.
    fn break_at(&mut self, width: i32) -> (i32, i32) {
        if width >= self.width {
            return (self.width, self.height);
        }
        if let Some((_, w, h)) = self.broken.iter().find(|b| b.0 == width) {
            return (*w, *h);
        }
        self.layout.set_width(width * pango::SCALE);
        let (w, h) = size(&self.layout);
        self.broken.push((width, w, h));
        (w, h)
    }

    // About the narrowest width at which the text fits in `height`, so the bubble hugs its lines.
    fn shrink_to(&mut self, height: i32) -> i32 {
        if height <= self.height {
            return self.width;
        }
        let fitting = self.broken.iter().filter(|b| b.2 <= height).map(|b| b.1);
        let mut fits = fitting.min().unwrap_or(self.width);
        // any narrower and the lines have too little room even with no gaps at their ends
        let mut low = (self.area / i64::from(height)) as i32;
        while fits - low > SLACK {
            let mid = (low + fits) / 2;
            let (w, h) = self.break_at(mid);
            if h > height || w > mid {
                low = mid + 1;
            } else {
                fits = w;
            }
        }
        fits
    }
}

fn size(layout: &pango::Layout) -> (i32, i32) {
    let (width, height) = layout.size();
    let pixels = |units: i32| (units + pango::SCALE - 1).div_euclid(pango::SCALE);
    (pixels(width), pixels(height))
}

fn area(layout: &pango::Layout) -> i64 {
    let mut area = 0;
    let mut line = layout.iter();
    loop {
        let (_, extents) = line.line_extents();
        area += i64::from(extents.width() / pango::SCALE) * i64::from(extents.height() / pango::SCALE);
        if !line.next_line() {
            return area;
        }
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct BubbleLayout {
        text: RefCell<Option<Text>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for BubbleLayout {
        const NAME: &'static str = "CourierBubbleLayout";
        type Type = super::BubbleLayout;
        type ParentType = gtk::LayoutManager;
    }

    impl ObjectImpl for BubbleLayout {}

    impl LayoutManagerImpl for BubbleLayout {
        fn request_mode(&self, widget: &gtk::Widget) -> gtk::SizeRequestMode {
            if label(widget).wraps() {
                gtk::SizeRequestMode::HeightForWidth
            } else {
                gtk::SizeRequestMode::ConstantSize
            }
        }

        fn measure(&self, widget: &gtk::Widget, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let label = label(widget);
            let own = label.layout();
            let horizontal = orientation == gtk::Orientation::Horizontal;
            if !label.wraps() {
                let (width, height) = size(&own);
                let n = if horizontal { width } else { height };
                return (n, n, -1, -1);
            }
            let mut slot = self.text.borrow_mut();
            if !slot.as_ref().is_some_and(|t| t.own == own && t.serial == own.serial()) {
                *slot = Some(Text::new(own));
            }
            let text = slot.as_mut().unwrap();
            let (min, natural) = match (horizontal, for_size) {
                (true, ..0) => (text.min_width, text.width),
                (true, height) => {
                    let width = text.shrink_to(height);
                    (width, width)
                }
                (false, ..0) => (text.height, text.height),
                (false, width) => {
                    let (_, height) = text.break_at(width);
                    (height, height)
                }
            };
            (min, natural, -1, -1)
        }

        fn allocate(&self, widget: &gtk::Widget, width: i32, _height: i32, _baseline: i32) {
            let label = label(widget);
            label.layout().set_width(if label.wraps() { width * pango::SCALE } else { -1 });
            // the sizes are settled, and the copy of a long text's layout is large
            self.text.take();
        }
    }

    fn label(widget: &gtk::Widget) -> &gtk::Label {
        widget.downcast_ref().expect("BubbleLayout sizes a label")
    }
}

glib::wrapper! {
    pub struct BubbleLayout(ObjectSubclass<imp::BubbleLayout>) @extends gtk::LayoutManager;
}

impl BubbleLayout {
    pub fn new() -> Self {
        glib::Object::new()
    }
}
