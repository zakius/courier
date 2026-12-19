// The emoji picker: one popover for the emoji button, Ctrl+. / Ctrl+; and
// the message box's "Insert Emoji".
//
// GtkEmojiChooser lays out all ~1900 emoji in flow boxes. With a COLRv1
// emoji font each layout records the glyph, so its first open cost about a
// second of CPU and 400 MB of glyph cache. GtkGridView and GtkListView don't
// fix that: they keep about 240 cells (GridView) or 200 rows (ListView)
// alive and measure each one. So this grid lays out only the lines in view,
// from a pool of line widgets that scrolling moves and refills.
use gtk::{gdk, gio, glib, pango, prelude::*};
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;

const COLS: usize = 8;
const CELL: i32 = 40; // an emoji's square
const HEADING: i32 = 32; // a section heading's line
const VIEW: i32 = 8 * CELL; // the grid's visible height

// GtkEmojiChooser's recent list, which every GTK app shares. GTK keeps 21.
const RECENT_SCHEMA: &str = "org.gtk.gtk4.Settings.EmojiChooser";
const RECENT_KEY: &str = "recently-used-emoji";
const MAX_RECENT: usize = 21;

// GtkEmojiChooser's sections: names and icons. Recent has no heading.
const RECENT: usize = 0;
const SECTIONS: [(&str, &str); 10] = [
    ("Recent", "emoji-recent-symbolic"),
    ("Smileys & People", "emoji-people-symbolic"),
    ("Body & Clothing", "emoji-body-symbolic"),
    ("Animals & Nature", "emoji-nature-symbolic"),
    ("Food & Drink", "emoji-food-symbolic"),
    ("Travel & Places", "emoji-travel-symbolic"),
    ("Activities", "emoji-activities-symbolic"),
    ("Objects", "emoji-objects-symbolic"),
    ("Symbols", "emoji-symbols-symbolic"),
    ("Flags", "emoji-flags-symbolic"),
];

// The emoji button beside the message box. The picker is built at its
// first open; Ctrl+. / Ctrl+; and the context menu open it too.
pub(super) fn button(text: &gtk::TextView) -> gtk::MenuButton {
    let button = gtk::MenuButton::builder().child(&gtk::Label::new(Some("🙂"))).direction(gtk::ArrowType::Up).valign(gtk::Align::End).tooltip_text("Emoji (Ctrl+.)").build();
    button.add_css_class("flat");
    {
        let text = text.clone();
        // runs at every open
        button.set_create_popup_func(move |button| {
            if button.popover().is_none() {
                button.set_popover(Some(&Picker::new(&text).popover));
            }
        });
    }
    // GtkTextView's own Ctrl+. and "Insert Emoji" open a GtkEmojiChooser
    // with its own copy of the recent list (#22). This hint turns both off;
    // it also asks input methods not to offer emoji.
    text.set_input_hints(text.input_hints() | gtk::InputHints::NO_EMOJI);
    let keys = gtk::EventControllerKey::new();
    let weak = button.downgrade();
    keys.connect_key_pressed(move |_, key, _, mods| {
        if !mods.contains(gdk::ModifierType::CONTROL_MASK) || (key != gdk::Key::period && key != gdk::Key::semicolon) {
            return glib::Propagation::Proceed;
        }
        if let Some(b) = weak.upgrade() {
            b.popup();
        }
        glib::Propagation::Stop
    });
    text.add_controller(keys);
    let insert = gio::SimpleAction::new("insert", None);
    let weak = button.downgrade();
    insert.connect_activate(move |_, _| {
        if let Some(b) = weak.upgrade() {
            b.popup();
        }
    });
    let actions = gio::SimpleActionGroup::new();
    actions.add_action(&insert);
    text.insert_action_group("emoji", Some(&actions));
    let menu = gio::Menu::new();
    let item = gio::MenuItem::new(Some("Insert _Emoji"), Some("emoji.insert"));
    item.set_attribute_value("accel", Some(&"<Control>period".to_variant()));
    // GTK's touch selection bubble leaves out items without an icon
    item.set_attribute_value("touch-icon", Some(&"face-smile-symbolic".to_variant()));
    menu.append_item(&item);
    text.set_extra_menu(Some(&menu));
    button
}

// Runs `f` once a popover's popdown is done, before the next frame. After
// its "closed" signal, popdown focuses the popover's parent (the emoji
// button, for both popovers here), so a focus change in "closed" is undone.
fn after_popdown(f: impl FnOnce() + 'static) {
    let mut f = Some(f);
    glib::idle_add_local_full(glib::Priority::HIGH, move || {
        if let Some(f) = f.take() {
            f();
        }
        glib::ControlFlow::Break
    });
}

// One emoji as the grid shows it: GTK's data entry for it (which is what
// the recent list stores) and its skin tone, 0 for none.
struct Emoji {
    item: glib::Variant, // (aussasasu)
    tone: u32,
    text: String,
}

impl Emoji {
    fn new(item: glib::Variant, tone: u32) -> Rc<Emoji> {
        let text = emoji_text(&codes(&item), tone);
        Rc::new(Emoji { item, tone, text })
    }
}

fn codes(item: &glib::Variant) -> Vec<u32> {
    item.child_value(0).fixed_array::<u32>().map(<[u32]>::to_vec).unwrap_or_default()
}

// The text of an emoji from GTK's code points. GTK marks where a skin tone
// goes with 0 (U+FE0F without a tone) or U+1F3FB (nothing without a tone).
fn emoji_text(codes: &[u32], tone: u32) -> String {
    let code = |c| match c {
        0 if tone == 0 => Some(0xfe0f),
        0 | 0x1f3fb if tone != 0 => Some(tone),
        0x1f3fb => None,
        c => Some(c),
    };
    codes.iter().filter_map(|&c| code(c)).filter_map(char::from_u32).collect()
}

fn has_tones(codes: &[u32]) -> bool {
    codes.iter().any(|&c| c == 0 || c == 0x1f3fb)
}

// The section of a group in GTK's data. Group 2 (hair components) joins
// Body & Clothing, as in GtkEmojiChooser.
fn section_of(group: u32) -> usize {
    match group {
        0 => 1,
        1 | 2 => 2,
        g => (g as usize).min(SECTIONS.len() - 1),
    }
}

// GTK's emoji list, the one GtkEmojiChooser shows, in the user's language
// when GTK has it: an a(aussasasu) of code points, name, localized name,
// keywords, localized keywords and group. The resource path and the format
// are GTK internals, not API (get_emoji_data in gtk/gtkemojichooser.c): the
// test gtk_emoji_data_loads fails if a GTK update changes them.
fn gtk_emoji_data() -> glib::Variant {
    let lang = pango::Language::default().to_str().to_string(); // "en-us", as GTK gets it
    let short = lang.split('-').next().unwrap_or_default().to_string();
    let ty = glib::VariantTy::new("a(aussasasu)").unwrap();
    match [lang, short, "en".to_string()].iter().find_map(|l| emoji_resource(l)) {
        Some(bytes) => glib::Variant::from_bytes_with_type(&bytes, ty),
        None => {
            // a GTK that moved its data: no crash on open, and the recents still work
            eprintln!("courier: GTK has no emoji data at /org/gtk/libgtk/emoji/");
            glib::Variant::array_from_iter_with_type(ty.element(), std::iter::empty::<glib::Variant>())
        }
    }
}

fn emoji_resource(lang: &str) -> Option<glib::Bytes> {
    let path = format!("/org/gtk/libgtk/emoji/{lang}.data");
    let lookup = || gio::resources_lookup_data(&path, gio::ResourceLookupFlags::NONE).ok();
    lookup().or_else(|| {
        // languages other than English come as files, registered when used
        let file = glib::system_data_dirs().into_iter().map(|d| d.join("gtk-4.0/emoji").join(format!("{lang}.gresource"))).find(|f| f.exists())?;
        gio::resources_register(&gio::Resource::load(file).ok()?);
        lookup()
    })
}

// Lower case without accents, so "creme" finds "crème", as in GtkEmojiChooser.
fn fold(s: &str) -> String {
    glib::normalize(s.to_lowercase(), glib::NormalizeMode::All).chars().filter(|c| !('\u{300}'..='\u{36f}').contains(c)).collect()
}

// An emoji's names and keywords, English and localized, folded.
fn words(item: &glib::Variant) -> String {
    let mut out = String::new();
    let mut add = |w: &str| {
        out.push_str(&fold(w));
        out.push(' ');
    };
    for field in (1..5).map(|i| item.child_value(i)) {
        match field.str() {
            Some(w) => add(w),
            None => field.iter().for_each(|w| add(w.str().unwrap_or_default())),
        }
    }
    out
}

fn split(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
}

// Whether every word of the (folded) query starts a word of `words`.
fn matches(words: &str, query: &str) -> bool {
    split(query).all(|q| split(words).any(|w| w.starts_with(q)))
}

// The recent list with `item` in front, as GtkEmojiChooser writes it.
fn add_recent(list: &glib::Variant, item: &glib::Variant, tone: u32) -> glib::Variant {
    let codes = item.child_value(0);
    let first = glib::Variant::tuple_from_iter([item.clone(), tone.to_variant()]);
    let rest = list.iter().filter(|old| old.child_value(0).child_value(0) != codes || old.child_value(1).get::<u32>() != Some(tone));
    glib::Variant::array_from_iter_with_type(glib::VariantTy::new("((aussasasu)u)").unwrap(), std::iter::once(first).chain(rest).take(MAX_RECENT))
}

// A line of the grid: a section's heading, or a row of emoji (a range of
// the shown list).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Line {
    Heading(usize),
    Row(usize, usize),
}

impl Line {
    fn height(self) -> i32 {
        match self {
            Line::Heading(_) => HEADING,
            Line::Row(..) => CELL,
        }
    }
}

// The lines for sections of `counts` emoji each: a heading (none for
// Recent), then rows of COLS, so each section starts on its own row.
fn lines(counts: &[usize]) -> Vec<Line> {
    let mut out = Vec::new();
    let mut start = 0;
    for (s, &n) in counts.iter().enumerate().filter(|(_, n)| **n > 0) {
        if s != RECENT {
            out.push(Line::Heading(s));
        }
        out.extend((start..start + n).step_by(COLS).map(|a| Line::Row(a, (a + COLS).min(start + n))));
        start += n;
    }
    out
}

// The row that shows emoji `i`.
fn line_of(lines: &[Line], i: usize) -> usize {
    lines.iter().position(|l| matches!(*l, Line::Row(a, b) if (a..b).contains(&i))).unwrap_or(0)
}

// The first emoji on line `l` or below it.
fn first_emoji(lines: &[Line], l: usize) -> usize {
    lines[l..].iter().find_map(|l| if let Line::Row(a, _) = *l { Some(a) } else { None }).unwrap_or(0)
}

// Where an arrow key moves the selection from emoji `i`: sideways to the
// next emoji, up or down to the same column of the next row (or its end).
fn step(lines: &[Line], n: usize, i: usize, dx: isize, dy: isize) -> usize {
    if dx != 0 {
        return i.saturating_add_signed(dx).min(n - 1);
    }
    let rows: Vec<(usize, usize)> = lines.iter().filter_map(|l| if let Line::Row(a, b) = *l { Some((a, b)) } else { None }).collect();
    let r = rows.iter().position(|&(a, b)| (a..b).contains(&i)).unwrap_or(0);
    match r.checked_add_signed(dy).and_then(|r| rows.get(r)) {
        Some(&(a, b)) => a + (i - rows[r].0).min(b - a - 1),
        None => i,
    }
}

// The section that line `l` belongs to.
fn section_at(lines: &[Line], l: usize) -> usize {
    lines[..=l].iter().rev().find_map(|l| if let Line::Heading(s) = *l { Some(s) } else { None }).unwrap_or(RECENT)
}

// The first line of section `s`: its heading, or Recent's first row.
fn section_start(lines: &[Line], s: usize) -> Option<usize> {
    if s == RECENT {
        return matches!(lines.first(), Some(Line::Row(..))).then_some(0);
    }
    lines.iter().position(|l| *l == Line::Heading(s))
}

// GTK's emoji list, loaded at the first open.
struct Data {
    emoji: Vec<(usize, Rc<Emoji>)>, // with its section
    words: OnceCell<Vec<String>>,   // for search, made at the first search
}

impl Data {
    fn load() -> Data {
        let emoji = gtk_emoji_data().iter().map(|item| (section_of(item.child_value(5).get().unwrap_or(0)), Emoji::new(item, 0))).collect();
        Data { emoji, words: OnceCell::new() }
    }

    fn words(&self) -> &[String] {
        self.words.get_or_init(|| self.emoji.iter().map(|(_, e)| words(&e.item)).collect())
    }
}

// A pooled line widget: a heading, or COLS emoji.
struct Slot {
    row: gtk::Fixed,
    heading: gtk::Label,
    cells: Vec<gtk::Label>,
    line: Cell<Option<usize>>, // the line it shows
}

struct Picker {
    popover: gtk::Popover,
    search: gtk::SearchEntry,
    stack: gtk::Stack,
    scroller: gtk::ScrolledWindow,
    grid: gtk::Fixed, // as tall as all the lines; holds the slots
    slots: Vec<Slot>,
    sections: Vec<gtk::Button>,
    tones: gtk::Popover,
    text: gtk::TextView,
    settings: gio::Settings,
    data: OnceCell<Data>,
    recent: RefCell<Vec<Rc<Emoji>>>, // read at each open
    shown: RefCell<Vec<Rc<Emoji>>>,
    n_recent: Cell<usize>, // how many of `shown` are recent ones
    lines: RefCell<Vec<Line>>,
    tops: RefCell<Vec<i32>>, // each line's y, then the grid's height
    selected: Cell<Option<usize>>,
    composing: Cell<bool>, // an input method is composing in the search
}

impl Picker {
    fn new(text: &gtk::TextView) -> Rc<Picker> {
        let search = gtk::SearchEntry::builder().placeholder_text("Search emoji").input_hints(gtk::InputHints::NO_EMOJI).build();
        let grid = gtk::Fixed::new();
        // the popover's final width from its first frame (refill sets the height)
        grid.set_size_request(COLS as i32 * CELL, VIEW);
        let scroller = gtk::ScrolledWindow::builder().child(&grid).hscrollbar_policy(gtk::PolicyType::Never).min_content_height(VIEW).max_content_height(VIEW).build();
        let empty = gtk::Label::new(Some("No emoji found"));
        empty.add_css_class("muted");
        let stack = gtk::Stack::new();
        stack.add_named(&scroller, Some("list"));
        stack.add_named(&empty, Some("empty"));
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        bar.set_homogeneous(true);
        bar.add_css_class("sections");
        let sections = SECTIONS
            .iter()
            .map(|(name, icon)| {
                let b = gtk::Button::from_icon_name(icon);
                b.set_tooltip_text(Some(name));
                b.set_focusable(false); // keys stay in the search
                bar.append(&b);
                b
            })
            .collect();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&search);
        body.append(&stack);
        body.append(&bar);
        let popover = gtk::Popover::builder().child(&body).build();
        popover.add_css_class("emoji-picker");
        search.set_key_capture_widget(Some(&popover));
        // enough to fill the view with the shortest lines, plus a part line
        let slots = (0..VIEW / HEADING + 2)
            .map(|_| {
                // not a Box: it mirrors its cells in right-to-left locales, and
                // an emoji the font draws as several glyphs pushes the next
                // ones aside, so cell_at would name the wrong emoji
                let row = gtk::Fixed::new();
                let heading = gtk::Label::new(None);
                heading.add_css_class("heading");
                heading.set_size_request(-1, HEADING);
                row.put(&heading, 0.0, 0.0);
                let cells = (0..COLS)
                    .map(|col| {
                        let cell = gtk::Label::new(None);
                        cell.add_css_class("emoji");
                        cell.set_size_request(CELL, CELL);
                        row.put(&cell, (col as i32 * CELL) as f64, 0.0);
                        cell
                    })
                    .collect();
                row.set_visible(false);
                grid.put(&row, 0.0, 0.0);
                Slot { row, heading, cells, line: Cell::new(None) }
            })
            .collect();
        let tones = gtk::Popover::new();
        tones.add_css_class("emoji-picker");
        tones.set_parent(&grid);
        let p = Rc::new(Picker {
            popover,
            search,
            stack,
            scroller,
            grid,
            slots,
            sections,
            tones,
            text: text.clone(),
            settings: gio::Settings::new(RECENT_SCHEMA),
            data: OnceCell::new(),
            recent: RefCell::default(),
            shown: RefCell::default(),
            n_recent: Cell::new(0),
            lines: RefCell::default(),
            tops: RefCell::default(),
            selected: Cell::new(None),
            composing: Cell::new(false),
        });
        p.wire();
        p
    }

    fn wire(self: &Rc<Self>) {
        {
            let p = self.clone();
            self.popover.connect_show(move |_| {
                *p.recent.borrow_mut() = p.settings.value(RECENT_KEY).iter().map(|r| Emoji::new(r.child_value(0), r.child_value(1).get().unwrap_or(0))).collect();
                p.refill();
            });
        }
        {
            let p = self.clone();
            self.popover.connect_map(move |_| {
                p.search.grab_focus();
            });
        }
        {
            let p = self.clone();
            self.popover.connect_closed(move |_| {
                p.search.set_text("");
                let text = p.text.clone();
                after_popdown(move || {
                    text.grab_focus();
                });
            });
        }
        {
            let p = self.clone();
            self.search.connect_changed(move |_| {
                if p.popover.is_visible() {
                    p.refill();
                }
            });
        }
        if let Some(text) = self.search.delegate().and_downcast::<gtk::Text>() {
            let p = self.clone();
            text.connect_preedit_changed(move |_, preedit| p.composing.set(!preedit.is_empty()));
        }
        {
            let p = self.clone();
            self.scroller.vadjustment().connect_value_changed(move |_| p.show_lines());
        }
        for (s, b) in self.sections.iter().enumerate() {
            let p = self.clone();
            b.connect_clicked(move |_| {
                if let Some(l) = section_start(&p.lines.borrow(), s) {
                    p.scroll_to(l);
                }
            });
        }
        {
            let p = self.clone();
            self.tones.connect_closed(move |_| {
                let p = p.clone();
                after_popdown(move || {
                    if p.popover.is_visible() {
                        p.search.grab_focus();
                    }
                });
            });
        }
        // a click picks the emoji it was pressed on; dragging off it cancels
        let click = gtk::GestureClick::new();
        let pressed = Rc::new(Cell::new(None));
        {
            let (p, pressed) = (self.clone(), pressed.clone());
            click.connect_pressed(move |_, _, x, y| pressed.set(p.cell_at(x, y)));
        }
        {
            let p = self.clone();
            click.connect_released(move |_, _, x, y| {
                if let Some(i) = p.cell_at(x, y).filter(|&i| pressed.get() == Some(i)) {
                    p.pick_shown(i);
                }
            });
        }
        self.grid.add_controller(click);
        let menu_click = gtk::GestureClick::new();
        menu_click.set_button(gdk::BUTTON_SECONDARY);
        {
            let p = self.clone();
            menu_click.connect_pressed(move |_, _, x, y| {
                if let Some(i) = p.cell_at(x, y) {
                    p.show_tones(i);
                }
            });
        }
        self.grid.add_controller(menu_click);
        let hold = gtk::GestureLongPress::new();
        {
            let p = self.clone();
            hold.connect_pressed(move |g, x, y| {
                if let Some(i) = p.cell_at(x, y).filter(|&i| has_tones(&codes(&p.shown.borrow()[i].item))) {
                    g.set_state(gtk::EventSequenceState::Claimed); // not a click as well
                    p.show_tones(i);
                }
            });
        }
        self.grid.add_controller(hold);
        // capture: before the search field takes the arrows and Enter
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let p = self.clone();
        keys.connect_key_pressed(move |_, key, _, mods| p.key(key, mods));
        self.popover.add_controller(keys);
    }

    // Lines for the recent emoji and the rest that match the search.
    fn refill(&self) {
        let query = fold(&self.search.text());
        let data = self.data.get_or_init(Data::load);
        let mut sections = vec![Vec::new(); SECTIONS.len()];
        sections[RECENT] = self.recent.borrow().iter().filter(|e| matches(&words(&e.item), &query)).cloned().collect();
        let words = (!query.is_empty()).then(|| data.words());
        for (k, (s, e)) in data.emoji.iter().enumerate() {
            if words.is_none_or(|w| matches(&w[k], &query)) {
                sections[*s].push(e.clone());
            }
        }
        let lines = lines(&sections.iter().map(Vec::len).collect::<Vec<_>>());
        let mut tops = vec![0];
        for l in &lines {
            tops.push(tops.last().unwrap() + l.height());
        }
        for (s, b) in self.sections.iter().enumerate() {
            b.set_sensitive(!sections[s].is_empty());
        }
        self.n_recent.set(sections[RECENT].len());
        *self.shown.borrow_mut() = sections.concat();
        self.stack.set_visible_child_name(if lines.is_empty() { "empty" } else { "list" });
        self.grid.set_size_request(COLS as i32 * CELL, *tops.last().unwrap());
        *self.lines.borrow_mut() = lines;
        *self.tops.borrow_mut() = tops;
        self.selected.set(None);
        for slot in &self.slots {
            slot.line.set(None);
        }
        self.scroll_to(0);
        self.show_lines(); // when it was at the top already
    }

    // Puts the lines in view into slots: line l always goes to slot l % n,
    // so a line keeps its widgets while it stays in view.
    fn show_lines(&self) {
        let top = self.scroller.vadjustment().value() as i32;
        let (lines, tops, shown) = (self.lines.borrow(), self.tops.borrow(), self.shown.borrow());
        let first = tops.partition_point(|&y| y <= top).saturating_sub(1);
        let mut used = vec![false; self.slots.len()];
        for l in (first..lines.len()).take_while(|&l| tops[l] < top + VIEW) {
            let slot = &self.slots[l % self.slots.len()];
            used[l % self.slots.len()] = true;
            if slot.line.get() == Some(l) {
                continue;
            }
            slot.line.set(Some(l));
            match lines[l] {
                Line::Heading(s) => {
                    slot.heading.set_label(SECTIONS[s].0);
                    slot.heading.set_visible(true);
                    slot.cells.iter().for_each(|c| c.set_visible(false));
                }
                Line::Row(a, b) => {
                    slot.heading.set_visible(false);
                    for (i, cell) in (a..).zip(&slot.cells) {
                        cell.set_visible(i < b);
                        if i < b {
                            cell.set_label(&shown[i].text);
                        }
                    }
                }
            }
            self.grid.move_(&slot.row, 0.0, tops[l] as f64);
        }
        for (slot, used) in self.slots.iter().zip(used) {
            slot.row.set_visible(used);
        }
        // the section in view, as GtkEmojiChooser marks it
        let current = (first < lines.len()).then(|| section_at(&lines, first));
        for (s, b) in self.sections.iter().enumerate() {
            if current == Some(s) {
                b.add_css_class("current");
            } else {
                b.remove_css_class("current");
            }
        }
        drop((lines, tops, shown));
        self.mark_selected();
    }

    fn mark_selected(&self) {
        let lines = self.lines.borrow();
        for slot in &self.slots {
            let Some(Line::Row(a, _)) = slot.line.get().map(|l| lines[l]) else { continue };
            for (i, cell) in (a..).zip(&slot.cells) {
                if self.selected.get() == Some(i) {
                    cell.add_css_class("selected");
                } else {
                    cell.remove_css_class("selected");
                }
            }
        }
    }

    // The emoji at a point of the grid.
    fn cell_at(&self, x: f64, y: f64) -> Option<usize> {
        let l = self.tops.borrow().partition_point(|&t| t as f64 <= y).checked_sub(1)?;
        let Some(&Line::Row(a, b)) = self.lines.borrow().get(l) else { return None };
        if x < 0.0 {
            return None;
        }
        let i = a + (x / CELL as f64) as usize;
        (i < b).then_some(i)
    }

    fn key(self: &Rc<Self>, key: gdk::Key, mods: gdk::ModifierType) -> glib::Propagation {
        // the skin tones' popover is a child of the grid: its keys come
        // through here; an input method composing in the search keeps its keys
        if self.tones.is_visible() || self.composing.get() {
            return glib::Propagation::Proceed;
        }
        if key == gdk::Key::Escape {
            self.popover.popdown();
            return glib::Propagation::Stop;
        }
        let n = self.shown.borrow().len();
        if n == 0 {
            return glib::Propagation::Proceed;
        }
        let lines = self.lines.borrow().clone();
        // keys act on the selected emoji while it is in view, else on the
        // first one in view
        let selected = self.selected.get().filter(|&i| self.in_view(line_of(&lines, i)));
        let here = selected.unwrap_or_else(|| first_emoji(&lines, self.top_line()));
        let arrow = |dx, dy| selected.map_or(here, |i| step(&lines, n, i, dx, dy));
        // Left and Right edit the search text until Up or Down selects an emoji
        let editing = selected.is_none() && !self.search.text().is_empty();
        let text_mods = mods.intersects(gdk::ModifierType::SHIFT_MASK | gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
        match key.to_lower() {
            gdk::Key::Left | gdk::Key::Right if editing || text_mods => return glib::Propagation::Proceed,
            gdk::Key::Left => self.select(arrow(-1, 0)),
            gdk::Key::Right => self.select(arrow(1, 0)),
            gdk::Key::Up => self.select(arrow(0, -1)),
            gdk::Key::Down => self.select(arrow(0, 1)),
            gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter => self.pick_shown(here),
            // the context menu keys: the skin tones
            gdk::Key::Menu => self.show_tones(here),
            gdk::Key::F10 if mods.contains(gdk::ModifierType::SHIFT_MASK) => self.show_tones(here),
            // as in GtkEmojiChooser: the next or previous section
            gdk::Key::n | gdk::Key::p if mods.contains(gdk::ModifierType::CONTROL_MASK) => {
                let section = section_at(&lines, line_of(&lines, here));
                let starts: Vec<usize> = (0..SECTIONS.len()).filter_map(|s| section_start(&lines, s)).collect();
                let k = starts.iter().position(|&l| section_at(&lines, l) == section).unwrap_or(0);
                let k = if key.to_lower() == gdk::Key::n { k.checked_add(1) } else { k.checked_sub(1) };
                if let Some(&l) = k.and_then(|k| starts.get(k)) {
                    self.scroll_to(l);
                    self.select(first_emoji(&lines, l));
                }
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    // Whether line `l` is wholly in view.
    fn in_view(&self, l: usize) -> bool {
        let top = self.scroller.vadjustment().value() as i32;
        let tops = self.tops.borrow();
        tops[l] >= top && tops[l + 1] <= top + VIEW
    }

    fn top_line(&self) -> usize {
        let top = self.scroller.vadjustment().value() as i32;
        self.tops.borrow().partition_point(|&y| y <= top).saturating_sub(1)
    }

    fn scroll_to(&self, l: usize) {
        let y = self.tops.borrow()[l];
        self.scroller.vadjustment().set_value(y as f64);
    }

    // Selects emoji `i` and scrolls its row into view.
    fn select(&self, i: usize) {
        self.selected.set(Some(i));
        let l = line_of(&self.lines.borrow(), i);
        let (top, bottom) = (self.tops.borrow()[l], self.tops.borrow()[l + 1]);
        let a = self.scroller.vadjustment();
        if (top as f64) < a.value() {
            a.set_value(top as f64);
        } else if bottom as f64 > a.value() + VIEW as f64 {
            a.set_value((bottom - VIEW) as f64);
        }
        self.mark_selected();
    }

    // The skin tones of emoji `i`, if it has them, in a popover over it.
    fn show_tones(self: &Rc<Self>, i: usize) {
        let e = self.shown.borrow()[i].clone();
        if !has_tones(&codes(&e.item)) {
            return;
        }
        self.select(i);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        for tone in std::iter::once(0).chain(0x1f3fb..=0x1f3ff) {
            let e = Emoji::new(e.item.clone(), tone);
            let b = gtk::Button::with_label(&e.text);
            b.add_css_class("emoji");
            let p = self.clone();
            b.connect_clicked(move |_| {
                p.tones.popdown();
                p.pick(&e, true);
            });
            row.append(&b);
        }
        let l = line_of(&self.lines.borrow(), i);
        let x = (i - first_emoji(&self.lines.borrow(), l)) as i32 * CELL;
        self.tones.set_child(Some(&row));
        self.tones.set_pointing_to(Some(&gdk::Rectangle::new(x, self.tops.borrow()[l], CELL, CELL)));
        self.tones.popup();
    }

    fn pick_shown(&self, i: usize) {
        let e = self.shown.borrow()[i].clone();
        // as in GtkEmojiChooser, a pick from Recent doesn't reorder it
        self.pick(&e, i >= self.n_recent.get());
    }

    // Inserts `e` at the cursor, as a paste does. Ctrl held keeps the
    // picker open for another, as in GtkEmojiChooser.
    fn pick(&self, e: &Emoji, remember: bool) {
        let buf = self.text.buffer();
        buf.begin_user_action();
        buf.delete_selection(true, self.text.is_editable());
        buf.insert_interactive_at_cursor(&e.text, self.text.is_editable());
        buf.end_user_action();
        self.text.scroll_mark_onscreen(&buf.get_insert());
        if remember {
            // read again: another app's GtkEmojiChooser may have changed it since the open
            let _ = self.settings.set_value(RECENT_KEY, &add_recent(&self.settings.value(RECENT_KEY), &e.item, e.tone));
        }
        let ctrl = self.popover.display().default_seat().and_then(|s| s.keyboard()).is_some_and(|k| k.modifier_state().contains(gdk::ModifierType::CONTROL_MASK));
        if !ctrl {
            self.popover.popdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(codes: &[u32], name: &str, keywords: &[&str], group: u32) -> glib::Variant {
        let kw: Vec<String> = keywords.iter().map(|k| k.to_string()).collect();
        (codes.to_vec(), name.to_string(), name.to_string(), kw.clone(), kw, group).to_variant()
    }

    #[test]
    fn gtk_emoji_data_loads() {
        // registers GTK's resources, also when there's no display to open
        let _ = gtk::init();
        let data = Data::load();
        assert!(data.emoji.len() > 1800, "{} emoji", data.emoji.len());
        let (section, first) = &data.emoji[0];
        assert_eq!((*section, first.text.as_str()), (1, "😀"));
        assert!(matches(&words(&first.item), "grin"));
        assert!(data.emoji.iter().any(|(_, e)| has_tones(&codes(&e.item))));
        let sections: Vec<usize> = data.emoji.iter().map(|(s, _)| *s).collect();
        assert!(sections.is_sorted() && sections[0] != RECENT && *sections.last().unwrap() == 9);
    }

    #[test]
    fn skin_tones_go_where_gtk_marks_them() {
        // thumbs up: the tone follows the base
        assert_eq!(emoji_text(&[0x1f44d, 0x1f3fb], 0), "👍");
        assert_eq!(emoji_text(&[0x1f44d, 0x1f3fb], 0x1f3fd), "👍🏽");
        // man running: without a tone, U+FE0F keeps the base an emoji
        assert_eq!(emoji_text(&[0x1f3c3, 0, 0x200d, 0x2642, 0xfe0f], 0), "\u{1f3c3}\u{fe0f}\u{200d}\u{2642}\u{fe0f}");
        assert_eq!(emoji_text(&[0x1f3c3, 0, 0x200d, 0x2642, 0xfe0f], 0x1f3ff), "\u{1f3c3}\u{1f3ff}\u{200d}\u{2642}\u{fe0f}");
        assert!(has_tones(&[0x1f44d, 0x1f3fb]) && !has_tones(&[0x1f600]));
    }

    #[test]
    fn search_matches_word_starts_in_names_and_keywords() {
        let w = words(&item(&[0x1f600], "grinning face", &["cheerful", "Happy"], 0));
        assert!(matches(&w, ""));
        assert!(matches(&w, "grin"));
        assert!(matches(&w, "face hap"));
        assert!(!matches(&w, "face sad"));
        assert!(!matches(&w, "inning")); // not a word start
    }

    #[test]
    fn search_finds_localized_words_with_or_without_accents() {
        let item = (vec![0x1f600u32], "grinning face", "uśmiechnięta twarz", vec!["happy"], vec!["Radość"], 0u32).to_variant();
        let w = words(&item);
        for q in ["grin", "happy", "usmiech", "uśmiech", "us\u{301}miech", "twarz rado", "RADOŚĆ"] {
            assert!(matches(&w, &fold(q)), "{q}");
        }
        assert!(!matches(&w, &fold("sad")));
    }

    #[test]
    fn recents_put_a_pick_first_without_repeats() {
        let ty = glib::VariantTy::new("((aussasasu)u)").unwrap();
        let entry = |code: u32, tone: u32| glib::Variant::tuple_from_iter([item(&[code], "x", &[], 0), tone.to_variant()]);
        let code = |e: glib::Variant| e.child_value(0).child_value(0).child_value(0).get::<u32>().unwrap();
        let list = glib::Variant::array_from_iter_with_type(ty, (0..MAX_RECENT as u32).map(|c| entry(0x1f600 + c, 0)));

        // a new one goes first and the oldest drops out
        let added = add_recent(&list, &item(&[0x1f400], "x", &[], 0), 0);
        assert_eq!((added.n_children(), code(added.child_value(0))), (MAX_RECENT, 0x1f400));
        assert_eq!(added.child_value(MAX_RECENT - 1), list.child_value(MAX_RECENT - 2));

        // one already there moves to the front
        let again = add_recent(&list, &item(&[0x1f605], "x", &[], 0), 0);
        assert_eq!((again.n_children(), code(again.child_value(0))), (MAX_RECENT, 0x1f605));
        assert_eq!(again.iter().filter(|e| code(e.clone()) == 0x1f605).count(), 1);

        // the same emoji in another tone is another entry
        let toned = add_recent(&again, &item(&[0x1f605], "x", &[], 0), 0x1f3fb);
        assert_eq!(toned.child_value(1), again.child_value(0));
    }

    #[test]
    fn sections_start_rows_of_their_own() {
        let lines = lines(&[3, 10, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(lines, vec![Line::Row(0, 3), Line::Heading(1), Line::Row(3, 11), Line::Row(11, 13), Line::Heading(3), Line::Row(13, 14)]);
        assert_eq!((section_start(&lines, RECENT), section_start(&lines, 3), section_start(&lines, 2)), (Some(0), Some(4), None));
        assert_eq!((section_at(&lines, 0), section_at(&lines, 3), section_at(&lines, 5)), (RECENT, 1, 3));
        assert_eq!((first_emoji(&lines, 1), first_emoji(&lines, 4)), (3, 13));
        assert_eq!(super::lines(&[0, 2, 0, 0, 0, 0, 0, 0, 0, 0])[0], Line::Heading(1));
    }

    #[test]
    fn arrows_keep_the_column() {
        let lines = lines(&[3, 10, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(step(&lines, 14, 2, 0, 1), 5); // Recent's 3rd to the 3rd smiley
        assert_eq!(step(&lines, 14, 10, 0, 1), 12); // past the short row's end: its last
        assert_eq!(step(&lines, 14, 12, 0, 1), 13);
        assert_eq!(step(&lines, 14, 4, 0, -1), 1);
        assert_eq!((step(&lines, 14, 1, 0, -1), step(&lines, 14, 13, 0, 1)), (1, 13)); // the edges stay
        assert_eq!((step(&lines, 14, 2, 1, 0), step(&lines, 14, 0, -1, 0), step(&lines, 14, 13, 1, 0)), (3, 0, 13));
        assert_eq!(line_of(&lines, 12), 3);
    }
}
