// Word effects: a chat's effect words and the emoji rain.
use super::*;

impl App {
    // A new message brings its effect words along.
    pub(super) fn learn_fx(&self, m: &Message) {
        let mut all = self.fx.words.borrow_mut();
        let Some(list) = all.get_mut(&m.thread_key) else { return };
        for e in &m.effects {
            let (a, b) = (byte_at(&m.text, e.o), byte_at(&m.text, e.o + e.l));
            let word = m.text[a..b].to_string();
            if !word.is_empty() && !list.iter().any(|w| w.word.to_lowercase() == word.to_lowercase()) {
                list.push(FxWord { word, emoji: e.emoji.clone() });
            }
        }
    }

    // "Word effects: 🎉 party" above the composer for the chat's effect words in the draft.
    pub(super) fn update_fx_bar(&self) {
        while let Some(c) = self.fx.bar.first_child() {
            self.fx.bar.remove(&c);
        }
        let b = self.compose.text.buffer();
        let text = b.text(&b.start_iter(), &b.end_iter(), false).to_lowercase();
        let found: Vec<FxWord> = self.fx.words.borrow().get(&*self.current.borrow()).into_iter().flatten().filter(|w| has_word(&text, &w.word.to_lowercase())).cloned().collect();
        self.fx.bar.set_visible(!found.is_empty());
        if found.is_empty() {
            return;
        }
        self.fx.bar.append(&gtk::Label::new(Some("Word effects:")));
        for w in found {
            let b = gtk::Button::with_label(&format!("{} {}", w.emoji, w.word));
            b.set_tooltip_text(Some("Preview the effect"));
            b.set_focusable(false);
            let app = APP.with(|a| a.borrow().clone());
            b.connect_clicked(move |_| {
                if let Some(app) = &app {
                    app.rain(&[w.emoji.clone()]);
                    app.compose.text.grab_focus();
                }
            });
            self.fx.bar.append(&b);
        }
    }

    // Emoji falling over the conversation. Off when the desktop turns animations off.
    pub(super) fn rain(&self, emojis: &[String]) {
        if emojis.is_empty() || !gtk::Settings::default().is_some_and(|s| s.is_gtk_enable_animations()) {
            return;
        }
        for d in self.fx.drops.take() {
            self.fx.layer.remove(&d.label);
        }
        let mut drops = vec![];
        for i in 0..28 {
            let label = gtk::Label::new(Some(&emojis[i % emojis.len()]));
            // a few sizes, not random ones: each loads the emoji font and draws the emoji again
            let size = [22, 28, 35, 44][i / emojis.len() % 4];
            let attrs = gtk::pango::AttrList::new();
            attrs.insert(gtk::pango::AttrSize::new_size_absolute(size * gtk::pango::SCALE));
            label.set_attributes(Some(&attrs));
            self.fx.layer.put(&label, -200.0, -200.0);
            drops.push(RainDrop { label, x: glib::random_double_range(0.0, 0.96), delay: glib::random_double_range(0.0, 0.9), dur: glib::random_double_range(1.6, 3.0), spin: glib::random_double_range(-60.0, 60.0) });
        }
        *self.fx.drops.borrow_mut() = drops;
        self.fx.layer.set_visible(true);
        let start = glib::monotonic_time();
        let gen = self.fx.gen.get() + 1;
        self.fx.gen.set(gen);
        let app = APP.with(|a| a.borrow().clone());
        self.fx.layer.add_tick_callback(move |layer, _| {
            let Some(app) = &app else { return glib::ControlFlow::Break };
            if app.fx.gen.get() != gen {
                return glib::ControlFlow::Break; // a newer rain took over
            }
            let t = (glib::monotonic_time() - start) as f64 / 1e6;
            let (w, h) = (layer.width() as f64, layer.height() as f64);
            if t > 4.0 {
                for d in app.fx.drops.take() {
                    layer.remove(&d.label);
                }
                layer.set_visible(false);
                return glib::ControlFlow::Break;
            }
            for d in app.fx.drops.borrow().iter() {
                let p = ((t - d.delay) / d.dur).clamp(0.0, 1.0);
                let tr = gtk::gsk::Transform::new()
                    .translate(&gtk::graphene::Point::new((d.x * w) as f32, (-60.0 + p * (h + 120.0)) as f32))
                    .rotate((d.spin * p) as f32);
                layer.set_child_transform(&d.label, Some(&tr));
            }
            glib::ControlFlow::Continue
        });
    }
}
