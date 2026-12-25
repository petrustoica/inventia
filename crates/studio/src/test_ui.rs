//! Headless egui driver for dialog behaviour tests: runs frames of a draw function, finds
//! widgets by the text they paint and clicks / types at them through raw input events.

use egui::epaint::Shape;

pub struct UiHarness {
    ctx: egui::Context,
    time: f64,
    texts: Vec<(String, egui::Rect)>,
    /// Every painted rectangle shape: (rect, textured = an image).
    rects: Vec<(egui::Rect, bool)>,
    size: egui::Vec2,
}

impl UiHarness {
    pub fn new() -> Self {
        Self::with_size(1280.0, 800.0)
    }

    /// A harness whose window is `width` x `height` points.
    pub fn with_size(width: f32, height: f32) -> Self {
        let ctx = egui::Context::default();
        crate::widgets::set_fonts(&ctx);
        Self { ctx, time: 0.0, texts: Vec::new(), rects: Vec::new(), size: egui::vec2(width, height) }
    }

    /// The window gets another size.
    pub fn resize(&mut self, width: f32, height: f32) {
        self.size = egui::vec2(width, height);
    }

    pub fn ctx(&self) -> &egui::Context {
        &self.ctx
    }

    /// Runs one frame with `events`, then records every text the frame painted.
    pub fn frame(&mut self, events: Vec<egui::Event>, mut draw: impl FnMut(&egui::Context)) {
        self.time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let out = self.ctx.run(raw, |ctx| draw(ctx));
        self.texts.clear();
        self.rects.clear();
        for clipped in &out.shapes {
            collect_texts(&clipped.shape, &mut self.texts);
            collect_rects(&clipped.shape, &mut self.rects);
        }
    }

    /// Lets windows size and place themselves (their first frame is invisible).
    pub fn settle(&mut self, mut draw: impl FnMut(&egui::Context)) {
        for _ in 0..3 {
            self.frame(Vec::new(), &mut draw);
        }
    }

    pub fn has_text(&self, needle: &str) -> bool {
        self.find(needle).is_some()
    }

    pub fn find(&self, needle: &str) -> Option<egui::Rect> {
        self.texts.iter().find(|(t, _)| t.contains(needle)).map(|(_, r)| *r)
    }

    /// How many painted texts equal `text`.
    pub fn texts_equal(&self, text: &str) -> usize {
        self.texts.iter().filter(|(t, _)| t == text).count()
    }

    /// Rect of the first painted text equal to `text`.
    pub fn find_exact(&self, text: &str) -> Option<egui::Rect> {
        self.texts.iter().find(|(t, _)| t == text).map(|(_, r)| *r)
    }

    /// Every rectangle shape the last frame painted (frames, buttons, images).
    pub fn painted_rects(&self) -> Vec<egui::Rect> {
        self.rects.iter().map(|(r, _)| *r).collect()
    }

    /// Rects of the images (textured rectangles) the last frame painted.
    pub fn image_rects(&self) -> Vec<egui::Rect> {
        self.rects.iter().filter(|(_, t)| *t).map(|(r, _)| *r).collect()
    }

    /// Every text the last frame painted, with its rect.
    pub fn texts_with_rects(&self) -> Vec<(String, egui::Rect)> {
        self.texts.clone()
    }

    /// Clicks the first painted text containing `needle`. Panics when nothing matches.
    pub fn click_text(&mut self, needle: &str, draw: impl FnMut(&egui::Context)) {
        let rect = self.find(needle).unwrap_or_else(|| panic!("no painted text contains {needle:?}: {:?}", self.texts));
        self.click_at(rect.center(), draw);
    }

    /// Clicks the last painted text equal to `text` (popups paint above the main layer).
    pub fn click_exact_text(&mut self, text: &str, draw: impl FnMut(&egui::Context)) {
        let rect = self
            .texts
            .iter()
            .rev()
            .find(|(t, _)| t == text)
            .map(|(_, r)| *r)
            .unwrap_or_else(|| panic!("no painted text equals {text:?}: {:?}", self.texts));
        self.click_at(rect.center(), draw);
    }

    /// Right-clicks the first painted text containing `needle` (opens its context menu).
    pub fn secondary_click_text(&mut self, needle: &str, draw: impl FnMut(&egui::Context)) {
        let rect = self.find(needle).unwrap_or_else(|| panic!("no painted text contains {needle:?}: {:?}", self.texts));
        self.click_with(rect.center(), egui::PointerButton::Secondary, draw);
    }

    /// Clicks at `pos` (points).
    pub fn click_at(&mut self, pos: egui::Pos2, draw: impl FnMut(&egui::Context)) {
        self.click_with(pos, egui::PointerButton::Primary, draw);
    }

    /// Drags with the primary button from `from` to `to` (points) in a few steps.
    pub fn drag(&mut self, from: egui::Pos2, to: egui::Pos2, mut draw: impl FnMut(&egui::Context)) {
        let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        self.frame(vec![egui::Event::PointerMoved(from)], &mut draw);
        self.frame(vec![button(from, true)], &mut draw);
        for i in 1..=4 {
            self.frame(vec![egui::Event::PointerMoved(from + (to - from) * (i as f32 / 4.0))], &mut draw);
        }
        self.frame(vec![button(to, false)], &mut draw);
        self.frame(Vec::new(), &mut draw);
    }

    fn click_with(&mut self, pos: egui::Pos2, which: egui::PointerButton, mut draw: impl FnMut(&egui::Context)) {
        self.frame(vec![egui::Event::PointerMoved(pos)], &mut draw);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: which,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        self.frame(vec![button(true)], &mut draw);
        self.frame(vec![button(false)], &mut draw);
        self.frame(Vec::new(), &mut draw);
    }

    pub fn press_key(&mut self, key: egui::Key, mut draw: impl FnMut(&egui::Context)) {
        let ev = |pressed| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        self.frame(vec![ev(true)], &mut draw);
        self.frame(vec![ev(false)], &mut draw);
    }
}

fn collect_texts(shape: &Shape, out: &mut Vec<(String, egui::Rect)>) {
    match shape {
        Shape::Text(t) => out.push((t.galley.text().to_string(), t.galley.rect.translate(t.pos.to_vec2()))),
        Shape::Vec(v) => v.iter().for_each(|s| collect_texts(s, out)),
        _ => {}
    }
}

fn collect_rects(shape: &Shape, out: &mut Vec<(egui::Rect, bool)>) {
    match shape {
        Shape::Rect(r) => out.push((r.rect, r.brush.is_some())),
        Shape::Vec(v) => v.iter().for_each(|s| collect_rects(s, out)),
        _ => {}
    }
}
