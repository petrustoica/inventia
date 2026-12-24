#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use egui::{Align2, Color32, FontId, Pos2, Rect, RichText, ScrollArea, Stroke, Ui, vec2};
use inventia_math::RebuildMetrics;

#[derive(Clone, Copy, Debug, Default)]
struct SpanStat {
    min: f64,
    max: f64,
    sum: f64,
    count: u64,
    last: f64,
}

pub type ClientPerfHistory = ProfilerTelemetry;

pub struct ProfilerTelemetry {
    pub open_separate_window: bool,
    pub adapter_label: String,
    pub recent_window: VecDeque<(Instant, f64)>,
    pub last_fps_text_update: Option<Instant>,
    pub smooth_fps: f64,
    pub smooth_ms: f64,
    frame_start: Option<Instant>,
    frame_times: VecDeque<f32>,
    last_frame_end: Option<Instant>,
    inter_frame_times: VecDeque<f32>,
    current_spans: HashMap<&'static str, f64>,
    span_stats: HashMap<&'static str, SpanStat>,
    tris: usize,
    edges: usize,
    parts: usize,
    server_metrics: Option<(u64, RebuildMetrics)>,
    last_preview_eval_ms: f64,
    events: VecDeque<String>,
    /// Retained-scene counters (last frame / last sync).
    scene_line: String,
    /// Frames that ran the 3D passes / only composited the cached 3D frame.
    frame_paths: (u64, u64),
}

impl ProfilerTelemetry {
    pub fn new() -> Self {
        Self {
            open_separate_window: Self::is_enabled(),
            adapter_label: String::new(),
            recent_window: VecDeque::with_capacity(30),
            last_fps_text_update: None,
            smooth_fps: 60.0,
            smooth_ms: 16.67,
            frame_start: None,
            frame_times: VecDeque::with_capacity(240),
            last_frame_end: None,
            inter_frame_times: VecDeque::with_capacity(240),
            current_spans: HashMap::new(),
            span_stats: HashMap::new(),
            tris: 0,
            edges: 0,
            parts: 0,
            server_metrics: None,
            last_preview_eval_ms: 0.0,
            events: VecDeque::with_capacity(80),
            scene_line: String::new(),
            frame_paths: (0, 0),
        }
    }

    #[inline(always)]
    pub fn is_enabled() -> bool {
        cfg!(any(debug_assertions, feature = "profiler"))
    }

    pub fn begin_frame(&mut self) {
        if !Self::is_enabled() {
            return;
        }
        self.frame_start = Some(Instant::now());
        self.current_spans.clear();
    }

    pub fn record_span(&mut self, name: &'static str, ms: f64) {
        if !Self::is_enabled() {
            return;
        }
        self.current_spans.insert(name, ms);
        let stat = self.span_stats.entry(name).or_insert(SpanStat {
            min: ms,
            max: ms,
            sum: 0.0,
            count: 0,
            last: ms,
        });
        stat.min = stat.min.min(ms);
        stat.max = stat.max.max(ms);
        stat.sum += ms;
        stat.count += 1;
        stat.last = ms;
    }

    /// Running counts of full 3D frames and composite-only frames.
    pub fn log_frame_path(&mut self, full_3d: u64, composite_only: u64) {
        self.frame_paths = (full_3d, composite_only);
    }

    pub fn record_counts(&mut self, tris: usize, edges: usize, parts: usize) {
        if !Self::is_enabled() {
            return;
        }
        self.tris = tris;
        self.edges = edges;
        self.parts = parts;
    }

    /// Per-frame retained-scene counters: draw calls, instances, triangles, culling,
    /// upload bytes, mesh streaming state.
    pub fn record_scene_stats(&mut self, scene: &inventia_render::SceneStats, frame: &inventia_render::SceneFrameStats) {
        if !Self::is_enabled() {
            return;
        }
        self.scene_line = format!(
            "Draws: {} | Instances: {}/{} (culled {}, edge-LOD {}) | Tris drawn: {} | Unique meshes: {} resident {} pending {} waiting {} | Upload: geo {} KiB, inst {} B | Arena: {} MiB | CPU mesh: {} MiB",
            frame.draw_calls,
            frame.instances_drawn,
            scene.drawables,
            frame.culled,
            frame.edge_lod_skipped,
            frame.triangles_drawn,
            scene.unique_meshes_drawn,
            frame.resident_meshes,
            scene.pending_jobs,
            scene.drawables_waiting,
            frame.geometry_upload_bytes / 1024,
            frame.instance_upload_bytes,
            frame.arena_bytes >> 20,
            scene.cpu_mesh_bytes >> 20,
        );
    }

    pub fn update_server_metrics(&mut self, epoch: u64, metrics: &RebuildMetrics) {
        if !Self::is_enabled() {
            return;
        }
        self.server_metrics = Some((epoch, metrics.clone()));
    }

    pub fn record_preview_eval(&mut self, eval_ms: f64) {
        if !Self::is_enabled() {
            return;
        }
        self.last_preview_eval_ms = eval_ms;
    }

    pub fn log_event(&mut self, msg: impl Into<String>) {
        if !Self::is_enabled() {
            return;
        }
        if self.events.len() >= 80 {
            self.events.pop_front();
        }
        self.events.push_back(msg.into());
    }

    pub fn record_frame(&mut self) {
        let now = Instant::now();
        let interval_ms = if let Some(prev) = self.last_frame_end {
            prev.elapsed().as_secs_f64() * 1000.0
        } else {
            16.67
        };
        self.record_frame_interval(now, interval_ms);
    }

    pub fn record_frame_interval(&mut self, now: Instant, interval_ms: f64) {
        self.recent_window.push_back((now, interval_ms));
        while let Some(&(ts, _)) = self.recent_window.front() {
            if now.duration_since(ts) > std::time::Duration::from_millis(100) {
                self.recent_window.pop_front();
            } else {
                break;
            }
        }
        let should_update = match self.last_fps_text_update {
            None => true,
            Some(t) => now.duration_since(t) >= std::time::Duration::from_millis(100),
        };
        if should_update && !self.recent_window.is_empty() {
            let avg_ms = self.recent_window.iter().map(|(_, ms)| *ms).sum::<f64>() / (self.recent_window.len() as f64);
            self.smooth_ms = avg_ms;
            self.smooth_fps = if avg_ms > 0.001 { 1000.0 / avg_ms } else { 0.0 };
            self.last_fps_text_update = Some(now);
        }
    }

    pub fn end_frame(&mut self) {
        if !Self::is_enabled() {
            return;
        }
        let now = Instant::now();
        if let Some(prev) = self.last_frame_end {
            let interval_ms = prev.elapsed().as_secs_f32() * 1000.0;
            if self.inter_frame_times.len() >= 240 {
                self.inter_frame_times.pop_front();
            }
            self.inter_frame_times.push_back(interval_ms);
            self.record_frame_interval(now, interval_ms as f64);
        }
        self.last_frame_end = Some(now);

        if let Some(start) = self.frame_start.take() {
            let dur_ms = start.elapsed().as_secs_f32() * 1000.0;
            if self.frame_times.len() >= 240 {
                self.frame_times.pop_front();
            }
            self.frame_times.push_back(dur_ms);
        }

        // Truthful idle stage decay: any stage not recorded on this frame displays 0.00 ms
        for (name, stat) in &mut self.span_stats {
            if !self.current_spans.contains_key(name) {
                stat.last = 0.0;
                if stat.count > 0 {
                    let avg = stat.sum / stat.count as f64;
                    let decayed = avg * 0.9;
                    stat.sum = decayed * stat.count as f64;
                }
            }
        }
    }

    pub fn draw_status_micro_bar(&mut self, ui: &mut Ui) {
        if !Self::is_enabled() {
            return;
        }
        let smooth_ms = self.smooth_ms;
        let smooth_fps = self.smooth_fps;
        let cpu_ms = self.frame_times.back().copied().unwrap_or(0.0);
        let (color, text_color) = if smooth_ms <= 16.67 {
            (Color32::from_rgb(28, 90, 45), Color32::from_rgb(140, 240, 160))
        } else if smooth_ms <= 33.33 {
            (Color32::from_rgb(120, 80, 20), Color32::from_rgb(250, 200, 100))
        } else {
            (Color32::from_rgb(120, 25, 25), Color32::from_rgb(255, 120, 120))
        };

        ui.horizontal(|ui| {
            egui::Frame::NONE
                .fill(color)
                .inner_margin(egui::Margin::symmetric(6, 2))
                .corner_radius(3.0)
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("{smooth_fps:.0} FPS | {smooth_ms:.1} ms (CPU: {cpu_ms:.1} ms)"))
                            .color(text_color)
                            .font(FontId::monospace(11.0)),
                    );
                });
            if ui
                .small_button(if self.open_separate_window {
                    "[Profiler ON]"
                } else {
                    "[Profiler]"
                })
                .clicked()
            {
                self.open_separate_window = !self.open_separate_window;
            }
        });
    }

    pub fn draw_profiler_window(&mut self, ctx: &egui::Context) {
        self.draw_profiler_ui(ctx);
    }

    pub fn draw_profiler_ui(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            let count = self.frame_times.len();
            let last_cpu_ms = self.frame_times.back().copied().unwrap_or(0.0);
            let avg_cpu_ms = if count > 0 {
                self.frame_times.iter().sum::<f32>() / count as f32
            } else {
                0.0
            };
            let mut sorted: Vec<f32> = self.frame_times.iter().copied().collect();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let p99_idx = ((count as f32 * 0.99).floor() as usize).min(count.saturating_sub(1));
            let p99_ms = sorted.get(p99_idx).copied().unwrap_or(0.0);

            let present_fps = self.smooth_fps;
            let display_ms = self.smooth_ms;

            ui.heading(RichText::new("[Profiler] INVENTIA Real-Time Telemetry").strong());
            if !self.adapter_label.is_empty() {
                ui.label(
                    RichText::new(&self.adapter_label)
                        .font(FontId::monospace(11.0))
                        .color(Color32::from_rgb(150, 190, 225)),
                );
            }
            ui.label(
                RichText::new(format!("3D frames: {} | composite-only frames: {}", self.frame_paths.0, self.frame_paths.1))
                    .font(FontId::monospace(11.0))
                    .color(Color32::from_rgb(150, 190, 225)),
            );
            ui.label(
                RichText::new(format!(
                    "Present: {present_fps:.0} FPS ({display_ms:.2} ms) | CPU Frame Work: {last_cpu_ms:.2} ms (Avg: {avg_cpu_ms:.2} ms, 99% Low: {p99_ms:.2} ms) | Tris: {} | Edges: {} | Parts: {}",
                    self.tris, self.edges, self.parts
                ))
                .font(FontId::monospace(12.0))
                .color(Color32::from_rgb(210, 225, 240)),
            );

            if !self.scene_line.is_empty() {
                ui.label(
                    RichText::new(&self.scene_line)
                        .font(FontId::monospace(11.0))
                        .color(Color32::from_rgb(190, 210, 170)),
                );
            }

            ui.add_space(6.0);
            draw_breakdown_bar(ui, &self.current_spans);

            ui.add_space(6.0);
            draw_history_graph(ui, &self.frame_times);

            ui.add_space(8.0);
            ui.columns(2, |cols| {
                cols[0].vertical(|ui| {
                    ui.label(
                        RichText::new("Client Stage Spans")
                            .strong()
                            .color(Color32::from_rgb(180, 205, 235)),
                    );
                    ScrollArea::vertical()
                        .id_salt("spans_scroll")
                        .max_height(140.0)
                        .show(ui, |ui| {
                            egui::Grid::new("spans_grid").striped(true).show(ui, |ui| {
                                ui.label("Stage");
                                ui.label("Last");
                                ui.label("Min");
                                ui.label("Avg");
                                ui.label("Max");
                                ui.end_row();
                                let mut keys: Vec<_> = self.span_stats.keys().copied().collect();
                                keys.sort();
                                for k in keys {
                                    let st = self.span_stats[k];
                                    let avg = if st.count > 0 {
                                        st.sum / st.count as f64
                                    } else {
                                        0.0
                                    };
                                    ui.label(k);
                                    ui.label(format!("{:.2}", st.last));
                                    ui.label(format!("{:.2}", st.min));
                                    ui.label(format!("{:.2}", avg));
                                    ui.label(format!("{:.2}", st.max));
                                    ui.end_row();
                                }
                            });
                        });
                });

                cols[1].vertical(|ui| {
                    ui.label(
                        RichText::new("Server OCCT & Preview Telemetry")
                            .strong()
                            .color(Color32::from_rgb(180, 205, 235)),
                    );
                    if let Some((epoch, m)) = &self.server_metrics {
                        ui.label(format!(
                            "Epoch: {epoch} | Total Rebuild: {:.2} ms",
                            m.total_ms
                        ));
                        ui.label(format!(
                            "Solve: {:.2} ms | Solid: {:.2} ms | Tess: {:.2} ms",
                            m.sketch_solve_ms, m.boolean_solid_ms, m.tessellate_ms
                        ));
                        if self.last_preview_eval_ms > 0.0 {
                            ui.label(format!(
                                "Live Preview Eval: {:.2} ms",
                                self.last_preview_eval_ms
                            ));
                        }
                        for f in &m.feature_timings {
                            ui.label(format!("  • {}: {:.2} ms", f.name, f.duration_ms));
                        }
                    } else {
                        ui.label(
                            RichText::new("No server rebuild data yet.")
                                .italics()
                                .color(Color32::GRAY),
                        );
                    }
                });
            });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Telemetry Event Log")
                        .strong()
                        .color(Color32::from_rgb(180, 205, 235)),
                );
                if ui.small_button("Clear Log").clicked() {
                    self.events.clear();
                }
            });
            ScrollArea::vertical()
                .id_salt("log_scroll")
                .max_height(110.0)
                .show(ui, |ui| {
                    for line in self.events.iter().rev() {
                        ui.label(
                            RichText::new(line)
                                .font(FontId::monospace(10.0))
                                .color(Color32::from_rgb(190, 195, 205)),
                        );
                    }
                });
        });
    }
}

fn draw_breakdown_bar(ui: &mut Ui, spans: &HashMap<&'static str, f64>) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 16.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, Color32::from_rgb(24, 28, 36));

    let categories = [
        ("network_drain", Color32::from_rgb(0, 180, 216)),
        ("picking", Color32::from_rgb(155, 93, 229)),
        ("scene_build_upload", Color32::from_rgb(247, 127, 0)),
        ("scene_sync", Color32::from_rgb(90, 200, 160)),
        ("egui_render", Color32::from_rgb(252, 191, 73)),
        ("gpu_submit_present", Color32::from_rgb(0, 245, 140)),
    ];

    let budget_ms = 16.67_f32;
    let mut left = rect.left();
    for (name, color) in categories {
        let ms = spans.get(name).copied().unwrap_or(0.0) as f32;
        let w = (ms / budget_ms) * rect.width();
        if w > 0.5 {
            let seg = Rect::from_min_max(
                Pos2::new(left, rect.top()),
                Pos2::new((left + w).min(rect.right()), rect.bottom()),
            );
            painter.rect_filled(seg, 1.0, color);
            left += w;
        }
    }
}

fn draw_history_graph(ui: &mut Ui, history: &VecDeque<f32>) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 54.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, Color32::from_rgb(16, 20, 26));

    let max_y = 35.0_f32;
    let y_for_ms = |ms: f32| rect.bottom() - (ms / max_y).clamp(0.0, 1.0) * rect.height();

    // 16.67 ms (60 Hz) guide
    let y_60 = y_for_ms(16.67);
    painter.line_segment(
        [Pos2::new(rect.left(), y_60), Pos2::new(rect.right(), y_60)],
        Stroke::new(1.0_f32, Color32::from_rgb(50, 160, 80)),
    );
    painter.text(
        Pos2::new(rect.right() - 4.0, y_60 - 2.0),
        Align2::RIGHT_BOTTOM,
        "16.7ms",
        FontId::monospace(8.0),
        Color32::from_rgb(50, 160, 80),
    );

    // 33.33 ms (30 Hz) guide
    let y_30 = y_for_ms(33.33);
    painter.line_segment(
        [Pos2::new(rect.left(), y_30), Pos2::new(rect.right(), y_30)],
        Stroke::new(1.0_f32, Color32::from_rgb(190, 140, 40)),
    );

    if history.len() < 2 {
        return;
    }
    let n = history.len() as f32;
    for i in 0..history.len() - 1 {
        let ms0 = history[i];
        let ms1 = history[i + 1];
        let x0 = rect.left() + (i as f32 / n) * rect.width();
        let x1 = rect.left() + ((i + 1) as f32 / n) * rect.width();
        let p0 = Pos2::new(x0, y_for_ms(ms0));
        let p1 = Pos2::new(x1, y_for_ms(ms1));
        let color = if ms1 <= 16.67 {
            Color32::from_rgb(80, 220, 120)
        } else if ms1 <= 33.33 {
            Color32::from_rgb(240, 180, 60)
        } else {
            Color32::from_rgb(250, 70, 70)
        };
        painter.line_segment([p0, p1], Stroke::new(1.5_f32, color));
    }
}
