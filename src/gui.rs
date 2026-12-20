//! Paint window for gr2-image.
//!
//! Paint on a canvas, then press "Export for GR2Analyst" to run the normal
//! gr2-image pipeline (colormap fitting + radar file writing) on the canvas.
//! Transparent canvas pixels become "no data" in the radar file.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};

use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, Vec2};
use image::{Rgba, RgbaImage};

use super::Fit;

const MAX_UNDO: usize = 15;

const SWATCHES: [(&str, [u8; 3]); 12] = [
    ("Light blue", [64, 128, 255]),
    ("Cyan", [0, 236, 236]),
    ("Light green", [0, 227, 0]),
    ("Green", [0, 144, 0]),
    ("Dark green", [0, 100, 0]),
    ("Yellow", [255, 255, 0]),
    ("Orange", [255, 144, 0]),
    ("Red", [255, 0, 0]),
    ("Dark red", [160, 0, 0]),
    ("Magenta", [255, 0, 255]),
    ("Purple", [160, 0, 200]),
    ("White", [255, 255, 255]),
];

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    Brush,
    Eraser,
    Line,
    Fill,
    Gradient,
}

pub fn run() {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 820.0]),
        ..Default::default()
    };

    let res = eframe::run_native(
        "GR2 Image Paint",
        options,
        Box::new(|_cc| Box::new(PaintApp::new())),
    );

    if let Err(e) = res {
        eprintln!("Failed to start window: {e}");
    }
}

struct PaintApp {
    canvas: RgbaImage,
    texture: Option<egui::TextureHandle>,
    dirty: bool,
    undo: Vec<RgbaImage>,

    tool: Tool,
    rgb: [u8; 3],
    rgb2: [u8; 3],
    radial: bool,
    tolerance: u32,
    brush: f32,

    was_down: bool,
    last: Option<(f32, f32)>,
    line_start: Option<(f32, f32)>,

    new_w: u32,
    new_h: u32,

    // Export settings
    radar: String,
    rays: u32,
    gates: u32,
    radius_km: f32,
    pos_x: f32,
    pos_y: f32,
    fit_idx: usize,
    fit_px: f32,
    fixed_palette: bool,
    last_fixed: bool,
    use_kmeans: bool,
    kmeans_k: u32,
    antialias: bool,
    smooth_idx: usize,
    out_dir: PathBuf,
    show_overlay: bool,

    status: String,
    rx: Option<Receiver<Result<Vec<String>, String>>>,
}

impl PaintApp {
    fn new() -> Self {
        Self {
            canvas: RgbaImage::from_pixel(1000, 1000, Rgba([0, 0, 0, 0])),
            texture: None,
            dirty: true,
            undo: Vec::new(),

            tool: Tool::Brush,
            rgb: [0, 227, 0],
            rgb2: [255, 0, 0],
            radial: false,
            tolerance: 0,
            brush: 20.0,

            was_down: false,
            last: None,
            line_start: None,

            new_w: 1000,
            new_h: 1000,

            radar: "KCYS".into(),
            rays: 1000,
            gates: 1000,
            radius_km: 100.0,
            pos_x: 0.5,
            pos_y: 0.5,
            fit_idx: 0,
            fit_px: 500.0,
            fixed_palette: true,
            last_fixed: true,
            use_kmeans: true,
            kmeans_k: 128,
            antialias: false,
            smooth_idx: 2,
            out_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            show_overlay: true,

            status: "Paint something, then press Export.".into(),
            rx: None,
        }
    }

    fn push_undo(&mut self) {
        self.undo.push(self.canvas.clone());
        if self.undo.len() > MAX_UNDO {
            self.undo.remove(0);
        }
    }

    fn do_undo(&mut self) {
        if let Some(img) = self.undo.pop() {
            self.canvas = img;
            self.dirty = true;
        }
    }

    fn fit(&self) -> Fit {
        match self.fit_idx {
            0 => Fit::Max,
            1 => Fit::Min,
            _ => Fit::Val(self.fit_px),
        }
    }

    /// Radius of radar coverage in canvas pixels (same maths as write_image).
    fn coverage_px(&self) -> f32 {
        let (w, h) = (self.canvas.width() as f32, self.canvas.height() as f32);
        match self.fit() {
            Fit::Max => w.hypot(h) / 2.0,
            Fit::Min => w.min(h) / 2.0,
            Fit::Val(v) => v,
        }
    }

    fn stamp(&mut self, cx: f32, cy: f32, color: Rgba<u8>) {
        let r = (self.brush / 2.0).max(0.5);
        let (w, h) = (self.canvas.width() as i32, self.canvas.height() as i32);
        let x0 = (cx - r).floor() as i32;
        let x1 = (cx + r).ceil() as i32;
        let y0 = (cy - r).floor() as i32;
        let y1 = (cy + r).ceil() as i32;

        for y in y0.max(0)..=y1.min(h - 1) {
            for x in x0.max(0)..=x1.min(w - 1) {
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                if dx * dx + dy * dy <= r * r {
                    self.canvas.put_pixel(x as u32, y as u32, color);
                }
            }
        }
        self.dirty = true;
    }

    fn stroke(&mut self, a: (f32, f32), b: (f32, f32), color: Rgba<u8>) {
        let dist = (b.0 - a.0).hypot(b.1 - a.1);
        let step = (self.brush * 0.3).max(1.0);
        let n = (dist / step).ceil().max(1.0) as usize;

        for i in 0..=n {
            let t = i as f32 / n as f32;
            self.stamp(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, color);
        }
    }

    /// All pixels connected to (x, y) whose colour is within `tolerance` of the clicked pixel.
    fn region(&self, x: u32, y: u32) -> Vec<(u32, u32)> {
        let (w, h) = (self.canvas.width(), self.canvas.height());
        let mut out = Vec::new();
        if x >= w || y >= h {
            return out;
        }

        let target = *self.canvas.get_pixel(x, y);
        let tol = self.tolerance as i32;
        let close = |p: &Rgba<u8>| (0..4).all(|i| (p[i] as i32 - target[i] as i32).abs() <= tol);

        let mut seen = vec![false; (w * h) as usize];
        let mut stack = vec![(x, y)];
        while let Some((px, py)) = stack.pop() {
            let i = (py * w + px) as usize;
            if seen[i] || !close(self.canvas.get_pixel(px, py)) {
                continue;
            }
            seen[i] = true;
            out.push((px, py));

            if px > 0 {
                stack.push((px - 1, py));
            }
            if px + 1 < w {
                stack.push((px + 1, py));
            }
            if py > 0 {
                stack.push((px, py - 1));
            }
            if py + 1 < h {
                stack.push((px, py + 1));
            }
        }
        out
    }

    fn flood_fill(&mut self, x: u32, y: u32, color: Rgba<u8>) {
        for (px, py) in self.region(x, y) {
            self.canvas.put_pixel(px, py, color);
        }
        self.dirty = true;
    }

    /// Fill the region under `start` with a gradient from the primary colour
    /// (at `start`) to the secondary colour (at `end`).
    fn gradient_fill(&mut self, start: (f32, f32), end: (f32, f32)) {
        if start.0 < 0.0 || start.1 < 0.0 {
            return;
        }
        let region = self.region(start.0 as u32, start.1 as u32);

        let (dx, dy) = (end.0 - start.0, end.1 - start.1);
        let len2 = dx * dx + dy * dy;
        let len = len2.sqrt();
        let (c1, c2) = (self.rgb, self.rgb2);

        for (px, py) in region {
            let (fx, fy) = (px as f32 + 0.5 - start.0, py as f32 + 0.5 - start.1);
            let t = if len < 1.0 {
                0.0
            } else if self.radial {
                (fx.hypot(fy) / len).clamp(0.0, 1.0)
            } else {
                ((fx * dx + fy * dy) / len2).clamp(0.0, 1.0)
            };

            let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
            self.canvas.put_pixel(px, py, Rgba([mix(c1[0], c2[0]), mix(c1[1], c2[1]), mix(c1[2], c2[2]), 255]));
        }
        self.dirty = true;
    }

    fn paint_color(&self) -> Rgba<u8> {
        match self.tool {
            Tool::Eraser => Rgba([0, 0, 0, 0]),
            _ => Rgba([self.rgb[0], self.rgb[1], self.rgb[2], 255]),
        }
    }

    fn export(&mut self) {
        if self.rx.is_some() {
            return;
        }

        if !self.canvas.pixels().any(|p| p[3] >= 128) {
            self.status = "The canvas is empty. Paint something first.".into();
            return;
        }

        let tmp = std::env::temp_dir().join("gr2paint_canvas.png");
        if let Err(e) = self.canvas.save(&tmp) {
            self.status = format!("Could not save temporary image: {e}");
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&self.out_dir) {
            self.status = format!("Could not create output folder: {e}");
            return;
        }
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(e) => {
                self.status = format!("Could not locate the program itself: {e}");
                return;
            }
        };

        // The conversion runs as a separate copy of this program in command-line
        // mode, so a crash in the converter can never take the paint window down
        // and every export starts from a completely clean state.
        let fit = match self.fit_idx {
            0 => "max".to_string(),
            1 => "min".to_string(),
            _ => format!("{}", self.fit_px),
        };
        let mut cli: Vec<String> = vec![
            "--pos".into(), self.pos_x.to_string(), self.pos_y.to_string(),
            "--res".into(), self.rays.to_string(), self.gates.to_string(),
            "--fit".into(), fit,
            "--radius".into(), self.radius_km.to_string(),
            "--smooth".into(), if self.fixed_palette { "0".to_string() } else { self.smooth_idx.to_string() },
            "--radar".into(), self.radar.trim().to_uppercase(),
        ];
        if self.fixed_palette {
            cli.push("--fixed".into());
        } else if self.use_kmeans {
            cli.push(format!("--kmeans={}", self.kmeans_k));
        }
        self.last_fixed = self.fixed_palette;
        if self.antialias {
            cli.push("--aa".into());
        }
        cli.push(tmp.to_string_lossy().to_string());

        let out = self.out_dir.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.status = "Exporting... (this can take a while with TSP / antialiasing)".into();

        std::thread::spawn(move || {
            let _ = tx.send(run_export(exe, cli, out));
        });
    }
}

fn list_dir(dir: &PathBuf) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn run_export(exe: PathBuf, cli: Vec<String>, out: PathBuf) -> Result<Vec<String>, String> {
    // Remove leftovers from an earlier crashed run
    for f in ["problem.out", "problem.tsp", "problem.par"] {
        let _ = std::fs::remove_file(out.join(f));
    }
    let before = list_dir(&out);

    let mut cmd = std::process::Command::new(exe);
    cmd.args(&cli).current_dir(&out);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let output = cmd.output().map_err(|e| format!("Could not start the converter: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    if !output.status.success() {
        return Err(format!(
            "The converter stopped unexpectedly ({}).\n{}\n{}",
            output.status,
            tail(&stderr, 8),
            tail(&stdout, 4)
        ));
    }
    if stdout.contains("occured while reading") {
        return Err(tail(&stdout, 4));
    }

    let mut created: Vec<String> = list_dir(&out)
        .into_iter()
        .filter(|f| !before.contains(f) || f == "colormap.pal")
        .filter(|f| f != "problem.out" && f != "problem.tsp" && f != "problem.par")
        .collect();
    created.sort();
    Ok(created)
}

impl eframe::App for PaintApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Export finished?
        if let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok(Ok(files)) => {
                    let note = if self.last_fixed {
                        "The palette is the same every export: load colormap.pal once, then just open each new NEXRAD file."
                    } else {
                        "This export made a NEW palette. Reload colormap.pal in GR2Analyst before opening the NEXRAD file, or colors will be wrong."
                    };
                    self.status = format!(
                        "Done! Files written to {}:\n{}\n\n{}",
                        self.out_dir.display(),
                        files.join(", "),
                        note
                    );
                    self.rx = None;
                }
                Ok(Err(e)) => {
                    self.status = format!("Export failed: {e}");
                    self.rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(200));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.status = "Export stopped unexpectedly.".into();
                    self.rx = None;
                }
            }
        }

        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Z)) {
            self.do_undo();
        }

        egui::SidePanel::left("controls")
            .min_width(290.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.controls(ui));
            });

        egui::CentralPanel::default().show(ctx, |ui| self.canvas_ui(ui, ctx));
    }
}

impl PaintApp {
    fn controls(&mut self, ui: &mut egui::Ui) {
        ui.heading("Tools");
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tool, Tool::Brush, "Brush");
            ui.selectable_value(&mut self.tool, Tool::Eraser, "Eraser");
            ui.selectable_value(&mut self.tool, Tool::Line, "Line");
            ui.selectable_value(&mut self.tool, Tool::Fill, "Fill");
            ui.selectable_value(&mut self.tool, Tool::Gradient, "Gradient");
        });
        if self.tool == Tool::Gradient {
            ui.label("Drag inside an area: primary color at the start, secondary at the end.");
            ui.checkbox(&mut self.radial, "Radial (start = center, drag distance = radius)");
        }
        if matches!(self.tool, Tool::Fill | Tool::Gradient) {
            ui.add(egui::Slider::new(&mut self.tolerance, 0..=255).text("Area tolerance"));
        }
        ui.add(egui::Slider::new(&mut self.brush, 1.0..=200.0).text("Size (px)"));

        ui.horizontal(|ui| {
            ui.label("Primary");
            ui.color_edit_button_srgb(&mut self.rgb);
            ui.label("Secondary");
            ui.color_edit_button_srgb(&mut self.rgb2);
            if ui.button("Swap").clicked() {
                std::mem::swap(&mut self.rgb, &mut self.rgb2);
            }
        });
        ui.label("Swatches: click = primary, right-click = secondary");
        ui.horizontal_wrapped(|ui| {
            for (name, c) in SWATCHES {
                let b = egui::Button::new("")
                    .fill(Color32::from_rgb(c[0], c[1], c[2]))
                    .min_size(Vec2::splat(22.0));
                let resp = ui.add(b).on_hover_text(name);
                if resp.secondary_clicked() {
                    self.rgb2 = c;
                } else if resp.clicked() {
                    self.rgb = c;
                    if self.tool == Tool::Eraser {
                        self.tool = Tool::Brush;
                    }
                }
            }
        });

        ui.horizontal(|ui| {
            if ui.button("Undo (Ctrl+Z)").clicked() {
                self.do_undo();
            }
            if ui.button("Clear").clicked() {
                self.push_undo();
                self.canvas = RgbaImage::from_pixel(
                    self.canvas.width(),
                    self.canvas.height(),
                    Rgba([0, 0, 0, 0]),
                );
                self.dirty = true;
            }
        });

        ui.separator();
        ui.heading("Canvas");
        ui.horizontal(|ui| {
            ui.add(egui::DragValue::new(&mut self.new_w).clamp_range(64..=4000));
            ui.label("x");
            ui.add(egui::DragValue::new(&mut self.new_h).clamp_range(64..=4000));
            if ui.button("New canvas").clicked() {
                self.canvas = RgbaImage::from_pixel(self.new_w, self.new_h, Rgba([0, 0, 0, 0]));
                self.undo.clear();
                self.dirty = true;
            }
        });
        ui.horizontal(|ui| {
            if ui.button("Open image...").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Images", &["png", "jpg", "jpeg", "bmp", "gif", "webp"])
                    .pick_file()
                {
                    match image::open(&path) {
                        Ok(img) => {
                            self.push_undo();
                            self.canvas = img.to_rgba8();
                            self.new_w = self.canvas.width();
                            self.new_h = self.canvas.height();
                            self.dirty = true;
                        }
                        Err(e) => self.status = format!("Could not open image: {e}"),
                    }
                }
            }
            if ui.button("Save PNG...").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("PNG", &["png"])
                    .set_file_name("painting.png")
                    .save_file()
                {
                    if let Err(e) = self.canvas.save(&path) {
                        self.status = format!("Could not save: {e}");
                    }
                }
            }
        });
        ui.label("Transparent areas = no radar data.");

        ui.separator();
        ui.heading("Radar export");
        ui.horizontal(|ui| {
            ui.label("Radar");
            ui.add(egui::TextEdit::singleline(&mut self.radar).desired_width(70.0));
        });
        ui.horizontal(|ui| {
            ui.label("Rays");
            ui.add(egui::DragValue::new(&mut self.rays).clamp_range(10..=3600));
            ui.label("Gates");
            ui.add(egui::DragValue::new(&mut self.gates).clamp_range(10..=3000));
        });
        ui.horizontal(|ui| {
            ui.label("Radius (km)");
            ui.add(egui::DragValue::new(&mut self.radius_km).clamp_range(1.0..=2000.0));
        });
        ui.add(egui::Slider::new(&mut self.pos_x, 0.0..=1.0).text("Radar X"));
        ui.add(egui::Slider::new(&mut self.pos_y, 0.0..=1.0).text("Radar Y"));
        egui::ComboBox::from_label("Fit")
            .selected_text(["Max", "Min", "Pixel radius"][self.fit_idx])
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.fit_idx, 0, "Max (corners fit)");
                ui.selectable_value(&mut self.fit_idx, 1, "Min (short side fits)");
                ui.selectable_value(&mut self.fit_idx, 2, "Pixel radius");
            });
        if self.fit_idx == 2 {
            ui.add(egui::DragValue::new(&mut self.fit_px).clamp_range(1.0..=10000.0).suffix(" px"));
        }
        ui.checkbox(&mut self.show_overlay, "Show radar coverage on canvas");

        ui.checkbox(&mut self.fixed_palette, "Fixed palette (recommended: load colormap.pal once)");
        if self.fixed_palette {
            ui.label("254 built-in colors, identical every export. Gradients are matched to the nearest palette color.");
        } else {
            ui.label("Adaptive: best color match, but a different palette every export. Reload it each time!");
            ui.checkbox(&mut self.use_kmeans, "Fit colormap with k-means");
            if self.use_kmeans {
                ui.add(egui::Slider::new(&mut self.kmeans_k, 1..=254).text("Colors"));
                ui.label("Use 200+ colors for smooth gradients.");
            } else {
                ui.label("Using fixed 216-color RGB colormap.");
            }
        }
        ui.checkbox(&mut self.antialias, "Antialias (slow)");
        if !self.fixed_palette {
            egui::ComboBox::from_label("Smoothing")
                .selected_text(["None", "Simulated annealing", "TSP (recommended)"][self.smooth_idx])
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.smooth_idx, 0, "None");
                    ui.selectable_value(&mut self.smooth_idx, 1, "Simulated annealing");
                    ui.selectable_value(&mut self.smooth_idx, 2, "TSP (recommended)");
                });
        }

        ui.horizontal(|ui| {
            if ui.button("Output folder...").clicked() {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    self.out_dir = dir;
                }
            }
            ui.label(self.out_dir.display().to_string());
        });

        let busy = self.rx.is_some();
        ui.add_space(6.0);
        if ui
            .add_enabled(!busy, egui::Button::new("Export for GR2Analyst").min_size(Vec2::new(240.0, 32.0)))
            .clicked()
        {
            self.export();
        }
        if busy {
            ui.spinner();
        }
        ui.add_space(6.0);
        ui.label(&self.status);
    }

    fn canvas_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.dirty || self.texture.is_none() {
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [self.canvas.width() as usize, self.canvas.height() as usize],
                self.canvas.as_raw(),
            );
            if let Some(t) = self.texture.as_mut() {
                t.set(img, egui::TextureOptions::NEAREST);
            } else {
                self.texture = Some(ctx.load_texture("canvas", img, egui::TextureOptions::NEAREST));
            }
            self.dirty = false;
        }

        let avail = ui.available_size();
        let (cw, ch) = (self.canvas.width() as f32, self.canvas.height() as f32);
        let scale = (avail.x / cw).min(avail.y / ch).max(0.01);
        let size = Vec2::new(cw * scale, ch * scale);

        let (area, response) = ui.allocate_exact_size(avail, Sense::click_and_drag());
        let rect = Rect::from_center_size(area.center(), size);

        let painter = ui.painter_at(area);
        painter.rect_filled(rect, 0.0, Color32::from_gray(28));
        if let Some(tex) = &self.texture {
            painter.image(
                tex.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }

        if self.show_overlay {
            let c = rect.min + Vec2::new(self.pos_x * cw, self.pos_y * ch) * scale;
            let r = self.coverage_px() * scale;
            let stroke = Stroke::new(1.5, Color32::from_rgb(255, 220, 0));
            painter.circle_stroke(c, r, stroke);
            painter.line_segment([c - Vec2::new(8.0, 0.0), c + Vec2::new(8.0, 0.0)], stroke);
            painter.line_segment([c - Vec2::new(0.0, 8.0), c + Vec2::new(0.0, 8.0)], stroke);
        }

        // Pointer -> canvas pixel coordinates
        let to_canvas = |p: Pos2| -> (f32, f32) {
            ((p.x - rect.min.x) / scale, (p.y - rect.min.y) / scale)
        };

        let down = response.is_pointer_button_down_on();
        let pos = ui.input(|i| i.pointer.latest_pos()).map(to_canvas);

        if down {
            if let Some(p) = pos {
                let color = self.paint_color();

                if !self.was_down {
                    // Stroke start
                    self.push_undo();
                    match self.tool {
                        Tool::Brush | Tool::Eraser => {
                            self.stamp(p.0, p.1, color);
                            self.last = Some(p);
                        }
                        Tool::Line | Tool::Gradient => self.line_start = Some(p),
                        Tool::Fill => {
                            if p.0 >= 0.0 && p.1 >= 0.0 {
                                self.flood_fill(p.0 as u32, p.1 as u32, color);
                            }
                        }
                    }
                } else if matches!(self.tool, Tool::Brush | Tool::Eraser) {
                    if let Some(l) = self.last {
                        self.stroke(l, p, color);
                    }
                    self.last = Some(p);
                }

                // Gradient preview
                if self.tool == Tool::Gradient {
                    if let Some(s) = self.line_start {
                        let a = rect.min + Vec2::new(s.0, s.1) * scale;
                        let b = rect.min + Vec2::new(p.0, p.1) * scale;
                        let st = Stroke::new(2.0, Color32::WHITE);
                        painter.line_segment([a, b], st);
                        if self.radial {
                            painter.circle_stroke(a, (b - a).length(), st);
                        }
                    }
                }

                // Line preview
                if self.tool == Tool::Line {
                    if let Some(s) = self.line_start {
                        let a = rect.min + Vec2::new(s.0, s.1) * scale;
                        let b = rect.min + Vec2::new(p.0, p.1) * scale;
                        painter.line_segment(
                            [a, b],
                            Stroke::new((self.brush * scale).max(1.0), Color32::from_rgb(self.rgb[0], self.rgb[1], self.rgb[2])),
                        );
                    }
                }
            }
            self.was_down = true;
        } else {
            if self.was_down && self.tool == Tool::Line {
                if let (Some(s), Some(e)) = (self.line_start, pos) {
                    let color = self.paint_color();
                    self.stroke(s, e, color);
                }
            }
            if self.was_down && self.tool == Tool::Gradient {
                if let (Some(s), Some(e)) = (self.line_start, pos) {
                    self.gradient_fill(s, e);
                }
            }
            self.line_start = None;
            self.last = None;
            self.was_down = false;
        }

        if down {
            ctx.request_repaint();
        }
    }
}
