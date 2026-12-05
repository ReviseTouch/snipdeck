//! Annotation editor manager.
//!
//! Owns the `AnnotateWindow` and ALL annotation geometry. The Slint side is a
//! dumb renderer: it reports pointer gestures and reflects the shape list +
//! a live "draft" shape that Rust maintains. Every shape is reduced to one
//! `Outline` (`shape_outline`), and both the on-screen preview and the saved
//! image are made from that outline, so they match.
//!
//! Flow (mirrors `translate_popup.rs`):
//!   1. `open(id, image)` shows the editor for a snip.
//!   2. Toolbar callbacks set tool/colour/size; canvas callbacks build shapes.
//!   3. On Save, `flatten` bakes the shapes onto the image at full resolution
//!      (tiny-skia for vectors, parley + skrifa for text) and stashes the result.
//!   4. `take_result()` (drained each app tick) hands the new image to the app,
//!      which rewrites the snip exactly like a crop.

use slint::{Brush, Color, ComponentHandle, Image, ModelRc, SharedPixelBuffer, SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use uuid::Uuid;

use crate::{AnnoShape, AnnotateWindow};

/// Colour-wheel display size in logical px — MUST match `annotate.slint`'s
/// `wheel` Rectangle so the selector dot lands exactly under the pointer.
const WHEEL_DISP: f32 = 168.0;
/// Resolution the wheel texture is generated at (downscaled to WHEEL_DISP).
const WHEEL_TEX: u32 = 256;

/// Tool codes, shared with `annotate.slint`:
/// 0 pen · 1 highlighter · 2 rectangle · 3 ellipse · 4 line · 5 arrow · 6 text
const TOOLS: usize = 7;
const TEXT_TOOL: usize = 6;

/// Per-tool default size in DISPLAY px at the fit zoom (index = tool code):
/// the stroke width, and for the text tool the letter height.
const DEFAULT_SIZES: [f32; TOOLS] = [4.0, 22.0, 4.0, 4.0, 4.0, 4.0, 26.0];
/// Per-tool default opacity, 0..1 (index = tool code). Highlighter starts low.
const DEFAULT_OPACITIES: [f32; TOOLS] = [1.0, 0.4, 1.0, 1.0, 1.0, 1.0, 1.0];

/// Size-slider bounds (DISPLAY px) for a tool. `annotate.slint`'s size slider
/// carries the same numbers.
fn size_bounds(tool: usize) -> (f32, f32) {
    if tool == TEXT_TOOL {
        (10.0, 96.0)
    } else {
        (1.0, 64.0)
    }
}

/// Window chrome: two 66 px pill rows (top + bottom) and the margin left
/// around the canvas.
const CHROME_H: f32 = 66.0 * 2.0;
const MARGIN_W: f32 = 48.0;
const MARGIN_H: f32 = 24.0;
/// The bottom pill (cancel + two sliders + save) needs this much.
const MIN_WIN_W: f32 = 760.0;

/// A press released closer than this (DISPLAY px) to where it began is a
/// click, not a shape.
const CLICK_SLOP: f32 = 3.0;
/// Freehand points closer together than this (DISPLAY px) are dropped.
const FREEHAND_STEP: f32 = 1.5;

type P = (f32, f32);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Pen,
    Highlighter,
    Rect,
    Ellipse,
    Line,
    Arrow,
    Text,
}

impl Kind {
    fn from_tool(t: usize) -> Kind {
        match t {
            1 => Kind::Highlighter,
            2 => Kind::Rect,
            3 => Kind::Ellipse,
            4 => Kind::Line,
            5 => Kind::Arrow,
            6 => Kind::Text,
            _ => Kind::Pen,
        }
    }
    fn freehand(self) -> bool {
        matches!(self, Kind::Pen | Kind::Highlighter)
    }
}

/// One annotation primitive in IMAGE-pixel coordinates.
struct Shape {
    kind: Kind,
    pts: Vec<P>,
    color: [u8; 4],
    stroke: f32, // image px
    text: String,
    text_size: f32, // image px
}

struct Shared {
    id: Option<Uuid>,
    base: Option<image::RgbaImage>,
    scale: f32, // EFFECTIVE display px per image px (= base_disp × zoom)
    base_disp: f32, // fit scale chosen at open (zoom 1.0)
    zoom: f32,
    tool: usize,
    /// Active colour as HSV: hue 0..360, saturation 0..1, value 0..1.
    hue: f32,
    sat: f32,
    val: f32,
    /// Per-tool size (DISPLAY px) and opacity (0..1), so each tool keeps its
    /// own feel as the user switches between them.
    sizes: [f32; TOOLS],
    opacities: [f32; TOOLS],
    /// Shapes are shared with the undo/redo snapshots, which would otherwise
    /// each hold a copy of every pen stroke drawn so far.
    shapes: Vec<Rc<Shape>>,
    draft: Option<Shape>,
    undo: Vec<Vec<Rc<Shape>>>,
    redo: Vec<Vec<Rc<Shape>>>,
    text_anchor: P,
    result: Option<(Uuid, image::RgbaImage)>,
}

impl Shared {
    /// Add a finished shape as one undoable step.
    fn push_shape(&mut self, shape: Shape) {
        self.undo.push(self.shapes.clone());
        self.redo.clear();
        self.shapes.push(Rc::new(shape));
    }

    /// The draw colour (HSV → RGB) with `tool`'s opacity folded into alpha.
    fn rgba(&self, tool: usize) -> [u8; 4] {
        let [r, g, b] = crate::color::hsv_to_rgb(self.hue, self.sat, self.val);
        [r, g, b, (255.0 * self.opacities[tool]).round().clamp(0.0, 255.0) as u8]
    }

    /// `tool`'s size in IMAGE px. Uses the BASE (fit) scale, not the zoomed
    /// one, so a shape is the same size whatever zoom it was drawn at —
    /// zooming only magnifies what is on screen.
    fn size_img(&self, tool: usize) -> f32 {
        self.sizes[tool] / self.base_disp
    }

    /// Commit what was typed into the text box as a text shape.
    fn commit_text(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let shape = Shape {
            kind: Kind::Text,
            pts: vec![self.text_anchor],
            color: self.rgba(TEXT_TOOL),
            stroke: 0.0,
            text: text.to_string(),
            text_size: self.size_img(TEXT_TOOL).max(4.0),
        };
        self.push_shape(shape);
    }
}

pub struct Annotator {
    window: Option<AnnotateWindow>,
    shared: Rc<RefCell<Shared>>,
}

impl Annotator {
    pub fn new() -> Self {
        Self {
            window: None,
            shared: Rc::new(RefCell::new(Shared {
                id: None,
                base: None,
                scale: 1.0,
                base_disp: 1.0,
                zoom: 1.0,
                tool: 0,
                hue: 0.0,
                sat: 1.0,
                val: 1.0,
                sizes: DEFAULT_SIZES,
                opacities: DEFAULT_OPACITIES,
                shapes: Vec::new(),
                draft: None,
                undo: Vec::new(),
                redo: Vec::new(),
                text_anchor: (0.0, 0.0),
                result: None,
            })),
        }
    }

    /// True while the editor window is on screen. Backed by live window
    /// visibility (the `window` field lingers `Some` after close), so the
    /// pump stays awake while the user is annotating and sleeps once closed.
    pub fn is_open(&self) -> bool {
        self.window
            .as_ref()
            .map_or(false, |w| w.window().is_visible())
    }

    /// An open editor holding work that closing it would lose.
    pub fn has_unsaved(&self) -> bool {
        self.window
            .as_ref()
            .filter(|w| w.window().is_visible())
            .is_some_and(|w| has_unsaved(&self.shared.borrow(), w))
    }

    /// The snip the open editor is working on, if one is open.
    pub fn editing(&self) -> Option<Uuid> {
        if self.is_open() {
            self.shared.borrow().id
        } else {
            None
        }
    }

    /// Bring the open editor back to the front.
    pub fn raise(&self) {
        if let Some(w) = &self.window {
            let _ = w.show();
            crate::window_env::keep_above(w);
            crate::window_env::set_frame_theme(w, true);
        }
    }

    /// Open the editor for snip `id`. The tool, colour, sizes and opacities
    /// are the ones the editor was last left with.
    pub fn open(
        &mut self,
        id: Uuid,
        image: image::RgbaImage,
    ) -> Result<(), slint::PlatformError> {
        let (iw, ih) = (image.width(), image.height());
        if iw == 0 || ih == 0 {
            return Ok(());
        }
        let (iwf, ihf) = (iw as f32, ih as f32);
        // Fit the snip into the room the screen has WITHOUT upscaling: large
        // snips shrink to fit, normal/small ones open at 1:1 (natural size).
        // The user zooms in with the zoom control instead of it opening
        // magnified. Without a monitor to measure, a size any screen holds.
        let (room_w, room_h) = crate::screen::primary_logical_size()
            .map(|(mw, mh)| {
                (
                    mw as f32 * 0.9 - MARGIN_W,
                    mh as f32 * 0.85 - CHROME_H - MARGIN_H,
                )
            })
            .filter(|&(w, h)| w >= 320.0 && h >= 200.0)
            .unwrap_or((1200.0, 580.0));
        let disp = (room_w / iwf).min(room_h / ihf).min(1.0).max(0.02);
        let cw = iwf * disp;
        let ch = ihf * disp;

        // Drop any previous editor so we never strand a window.
        if let Some(w) = self.window.take() {
            let _ = w.hide();
        }
        {
            let mut s = self.shared.borrow_mut();
            s.id = Some(id);
            s.scale = disp;
            s.base_disp = disp;
            s.zoom = 1.0;
            s.shapes.clear();
            s.draft = None;
            s.undo.clear();
            s.redo.clear();
            s.text_anchor = (0.0, 0.0);
            s.result = None;
            s.base = None; // set after we build the Slint texture below
        }

        let w = AnnotateWindow::new()?;
        let buf = SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(image.as_raw(), iw, ih);
        w.set_snip_image(Image::from_rgba8(buf));
        self.shared.borrow_mut().base = Some(image);

        w.set_canvas_w(cw);
        w.set_canvas_h(ch);
        w.set_disp_scale(disp);
        w.set_tool(self.shared.borrow().tool as i32);
        w.set_editing_text(false);
        w.set_shapes(ModelRc::new(VecModel::from(Vec::<AnnoShape>::new())));
        w.set_draft_commands(SharedString::new());
        w.set_drafting(false);
        w.set_zoom_label(SharedString::from(format!("{}%", (disp * 100.0).round() as i32)));
        w.set_wheel_image(crate::color::make_color_wheel(WHEEL_TEX));
        apply_style(&w, &self.shared.borrow());

        self.wire(&w);

        // Size + centre the window around the canvas.
        let win_w = (cw + MARGIN_W).max(MIN_WIN_W);
        let win_h = ch + CHROME_H + MARGIN_H;
        w.set_start_w(win_w);
        w.set_start_h(win_h);
        w.window()
            .set_size(slint::LogicalSize::new(win_w, win_h));
        if let Some((px, py)) = crate::screen::centre_on_cursor_monitor(win_w, win_h) {
            w.window().set_position(slint::PhysicalPosition::new(px, py));
        }

        // The window's own close button goes through the same confirmation as
        // Cancel and Esc: it used to discard every shape without asking.
        let shared_close = self.shared.clone();
        let weak_close = w.as_weak();
        w.window().on_close_requested(move || {
            let unsaved = weak_close
                .upgrade()
                .is_some_and(|c| has_unsaved(&shared_close.borrow(), &c));
            if unsaved {
                if let Some(c) = weak_close.upgrade() {
                    c.set_confirm_discard(true);
                }
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            let mut st = shared_close.borrow_mut();
            st.id = None;
            st.base = None;
            slint::CloseRequestResponse::HideWindow
        });

        w.show()?;
        crate::window_env::keep_above(&w);
        // The editor is dark whatever the desktop is; so is its frame.
        crate::window_env::set_frame_theme(&w, true);
        self.window = Some(w);
        Ok(())
    }

    /// Wire every editor callback to the shared geometry state.
    fn wire(&self, w: &AnnotateWindow) {
        let sh = &self.shared;

        // --- Tool / colour / size ---
        let s = sh.clone();
        let weak = w.as_weak();
        w.on_set_tool(move |n| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            {
                let mut st = s.borrow_mut();
                // Text still in the box is kept, not thrown away with the tool.
                if c.get_editing_text() {
                    st.commit_text(c.get_pending_text().as_str());
                }
                st.tool = (n.max(0) as usize).min(TOOLS - 1);
            }
            c.set_tool(s.borrow().tool as i32);
            c.set_editing_text(false);
            apply_style(&c, &s.borrow()); // load this tool's size/opacity
            rebuild(&weak, &s);
        });

        // Colour wheel: pointer (x, y) within a `size`-px wheel → hue + sat.
        let s = sh.clone();
        let weak = w.as_weak();
        w.on_pick_wheel(move |x, y, size| {
            {
                let mut st = s.borrow_mut();
                let r = (size / 2.0).max(1.0);
                let (dx, dy) = (x - r, y - r);
                let dist = (dx * dx + dy * dy).sqrt();
                st.sat = (dist / r).min(1.0);
                st.hue = dy.atan2(dx).to_degrees().rem_euclid(360.0);
            }
            if let Some(c) = weak.upgrade() {
                apply_style(&c, &s.borrow());
            }
        });

        // A preset swatch.
        let s = sh.clone();
        let weak = w.as_weak();
        w.on_pick_color(move |col| {
            {
                let mut st = s.borrow_mut();
                let (h, sat, val) =
                    crate::color::rgb_to_hsv([col.red(), col.green(), col.blue()]);
                // A grey has no hue: the selector stays on the one it had.
                if sat > 0.0 {
                    st.hue = h;
                }
                st.sat = sat;
                st.val = val;
            }
            if let Some(c) = weak.upgrade() {
                apply_style(&c, &s.borrow());
            }
        });

        // Brightness (HSV value) slider, 0..100.
        let s = sh.clone();
        let weak = w.as_weak();
        w.on_set_brightness(move |v| {
            s.borrow_mut().val = (v / 100.0).clamp(0.0, 1.0);
            if let Some(c) = weak.upgrade() {
                apply_style(&c, &s.borrow());
            }
        });

        let s = sh.clone();
        let weak = w.as_weak();
        w.on_zoom_in(move || zoom_by(&s, &weak, 1.25));

        let s = sh.clone();
        let weak = w.as_weak();
        w.on_zoom_out(move || zoom_by(&s, &weak, 0.8));

        let s = sh.clone();
        let weak = w.as_weak();
        w.on_zoom_reset(move || zoom_reset(&s, &weak));

        // Size (display px) for the current tool.
        let s = sh.clone();
        let weak = w.as_weak();
        w.on_set_width_px(move |v| {
            {
                let mut st = s.borrow_mut();
                let t = st.tool;
                let (lo, hi) = size_bounds(t);
                st.sizes[t] = v.round().clamp(lo, hi);
            }
            if let Some(c) = weak.upgrade() {
                apply_style(&c, &s.borrow());
            }
        });

        // Opacity (slider gives 10..100) for the current tool.
        let s = sh.clone();
        let weak = w.as_weak();
        w.on_set_opacity(move |v| {
            {
                let mut st = s.borrow_mut();
                let t = st.tool;
                st.opacities[t] = (v.round() / 100.0).clamp(0.1, 1.0);
            }
            if let Some(c) = weak.upgrade() {
                apply_style(&c, &s.borrow());
            }
        });

        // --- Drawing ---
        let s = sh.clone();
        let weak = w.as_weak();
        w.on_draw_begin(move |x, y| {
            let mut st = s.borrow_mut();
            if st.tool == TEXT_TOOL {
                return;
            }
            let kind = Kind::from_tool(st.tool);
            let mut pts = vec![(x, y)];
            if !kind.freehand() {
                pts.push((x, y));
            }
            st.draft = Some(Shape {
                kind,
                pts,
                color: st.rgba(st.tool),
                stroke: st.size_img(st.tool).max(0.3),
                text: String::new(),
                text_size: 0.0,
            });
            if let Some(c) = weak.upgrade() {
                push_draft(&c, &st);
            }
        });

        let s = sh.clone();
        let weak = w.as_weak();
        w.on_draw_move(move |x, y| {
            let mut st = s.borrow_mut();
            let step = FREEHAND_STEP / st.scale;
            let mut moved = false;
            if let Some(d) = st.draft.as_mut() {
                if d.kind.freehand() {
                    let far = d
                        .pts
                        .last()
                        .map(|&(lx, ly)| (x - lx).hypot(y - ly) >= step)
                        .unwrap_or(true);
                    if far {
                        d.pts.push((x, y));
                        moved = true;
                    }
                } else if let Some(last) = d.pts.last_mut() {
                    *last = (x, y);
                    moved = true;
                }
            }
            if moved {
                if let Some(c) = weak.upgrade() {
                    push_draft(&c, &st);
                }
            }
        });

        let s = sh.clone();
        let weak = w.as_weak();
        w.on_draw_end(move |x, y| {
            {
                let mut st = s.borrow_mut();
                let slop = CLICK_SLOP / st.scale;
                if let Some(mut d) = st.draft.take() {
                    if !d.kind.freehand() {
                        if let Some(last) = d.pts.last_mut() {
                            *last = (x, y);
                        }
                    }
                    if shape_valid(&d, slop) {
                        st.push_shape(d);
                    }
                }
            }
            rebuild(&weak, &s);
        });

        // --- Text ---
        let s = sh.clone();
        let weak = w.as_weak();
        w.on_place_text(move |x, y| {
            s.borrow_mut().text_anchor = (x, y);
            if let Some(c) = weak.upgrade() {
                apply_style(&c, &s.borrow()); // moves the text box to the anchor
                c.set_editing_text(true);
            }
        });

        let s = sh.clone();
        let weak = w.as_weak();
        w.on_commit_text(move |txt| {
            s.borrow_mut().commit_text(txt.as_str());
            if let Some(c) = weak.upgrade() {
                c.set_editing_text(false);
            }
            rebuild(&weak, &s);
        });

        // --- Undo / redo / clear ---
        let s = sh.clone();
        let weak = w.as_weak();
        w.on_undo(move || {
            {
                let mut st = s.borrow_mut();
                if let Some(prev) = st.undo.pop() {
                    let cur = std::mem::replace(&mut st.shapes, prev);
                    st.redo.push(cur);
                }
            }
            rebuild(&weak, &s);
        });

        let s = sh.clone();
        let weak = w.as_weak();
        w.on_redo(move || {
            {
                let mut st = s.borrow_mut();
                if let Some(next) = st.redo.pop() {
                    let cur = std::mem::replace(&mut st.shapes, next);
                    st.undo.push(cur);
                }
            }
            rebuild(&weak, &s);
        });

        let s = sh.clone();
        let weak = w.as_weak();
        w.on_clear_all(move || {
            {
                let mut st = s.borrow_mut();
                if !st.shapes.is_empty() {
                    let cur = std::mem::take(&mut st.shapes);
                    st.undo.push(cur);
                    st.redo.clear();
                }
            }
            rebuild(&weak, &s);
        });

        // --- Cancel / save ---
        let s = sh.clone();
        let weak = w.as_weak();
        w.on_cancel(move || {
            {
                let mut st = s.borrow_mut();
                st.id = None;
                st.base = None;
            }
            if let Some(c) = weak.upgrade() {
                let _ = c.hide();
            }
        });

        let s = sh.clone();
        let weak = w.as_weak();
        w.on_save(move || {
            {
                let mut st = s.borrow_mut();
                // Nothing drawn: the snip is left as it is, not rewritten.
                let baked = match (st.id, st.base.as_ref()) {
                    (Some(id), Some(base)) if !st.shapes.is_empty() => {
                        Some((id, flatten(base, &st.shapes)))
                    }
                    _ => None,
                };
                st.result = baked;
                st.base = None;
                st.id = None;
            }
            if let Some(c) = weak.upgrade() {
                let _ = c.hide();
            }
        });
    }

    /// Drained each app tick: the freshly flattened image to write back, if the
    /// user just saved. Returns once, then clears.
    pub fn take_result(&mut self) -> Option<(Uuid, image::RgbaImage)> {
        self.shared.borrow_mut().result.take()
    }
}

// ---- UI model construction -------------------------------------------------

/// Shapes drawn, or text typed but not yet committed.
fn has_unsaved(s: &Shared, w: &AnnotateWindow) -> bool {
    !s.shapes.is_empty() || (w.get_editing_text() && !w.get_pending_text().is_empty())
}

fn brush(c: [u8; 4]) -> Brush {
    Brush::SolidColor(Color::from_argb_u8(c[3], c[0], c[1], c[2]))
}

fn transparent() -> Brush {
    Brush::SolidColor(Color::from_argb_u8(0, 0, 0, 0))
}

/// Reflect the current tool's size/opacity/colour into the editor chrome: the
/// sliders, the colour chip, the wheel's selector position + brightness
/// slider, and the text box (place, letter height, colour).
fn apply_style(c: &AnnotateWindow, s: &Shared) {
    let t = s.tool;
    c.set_stroke_display(s.sizes[t]);
    c.set_opacity_pct(s.opacities[t] * 100.0);
    c.set_fill_opacity(s.opacities[t]);
    c.set_view_zoom(s.zoom);
    let [r, g, b] = crate::color::hsv_to_rgb(s.hue, s.sat, s.val);
    c.set_current_color(brush([r, g, b, 255]));
    c.set_brightness(s.val * 100.0);
    // Selector dot: centre + sat·R in the hue direction (matches the texture).
    let rr = WHEEL_DISP / 2.0;
    let ang = s.hue.to_radians();
    c.set_wheel_sel_x(rr + s.sat * rr * ang.cos());
    c.set_wheel_sel_y(rr + s.sat * rr * ang.sin());
    // The text box shows the text as it will be committed.
    c.set_text_color(brush(s.rgba(TEXT_TOOL)));
    c.set_text_disp_size(s.size_img(TEXT_TOOL).max(4.0) * s.scale);
    c.set_text_x(s.text_anchor.0 * s.scale);
    c.set_text_y(s.text_anchor.1 * s.scale);
}

/// Push the in-progress draft shape to the window for live preview.
fn push_draft(c: &AnnotateWindow, s: &Shared) {
    if let Some(d) = &s.draft {
        let a = build_anno(d, s.scale);
        c.set_drafting(true);
        c.set_draft_stroke(a.stroke);
        c.set_draft_width(a.width);
        c.set_draft_fill(a.fill);
        c.set_draft_commands(a.commands);
    }
}

/// Rebuild the committed-shape model + undo/redo state, and clear the draft.
fn rebuild(weak: &slint::Weak<AnnotateWindow>, sh: &Rc<RefCell<Shared>>) {
    let Some(c) = weak.upgrade() else {
        return;
    };
    let s = sh.borrow();
    let scale = s.scale;
    let items: Vec<AnnoShape> = s.shapes.iter().map(|sp| build_anno(sp, scale)).collect();
    c.set_shapes(ModelRc::new(VecModel::from(items)));
    c.set_drafting(false);
    c.set_draft_commands(SharedString::new());
    c.set_can_undo(!s.undo.is_empty());
    c.set_can_redo(!s.redo.is_empty());
}

/// Recompute canvas size + scale + zoom label from the current zoom, then
/// rebuild shape paths. The label shows the EFFECTIVE size vs native pixels
/// (so a shrunk-to-fit large snip reads e.g. "48%", a 1:1 snip "100%").
fn refresh_zoom(sh: &Rc<RefCell<Shared>>, weak: &slint::Weak<AnnotateWindow>) {
    if let Some(c) = weak.upgrade() {
        let s = sh.borrow();
        let (iw, ih) = s
            .base
            .as_ref()
            .map(|b| (b.width() as f32, b.height() as f32))
            .unwrap_or((1.0, 1.0));
        c.set_canvas_w(iw * s.scale);
        c.set_canvas_h(ih * s.scale);
        c.set_disp_scale(s.scale);
        c.set_zoom_label(SharedString::from(format!("{}%", (s.scale * 100.0).round() as i32)));
        apply_style(&c, &s); // the text box and the size preview follow the zoom
    }
    rebuild(weak, sh);
}

/// Multiply the zoom by `factor` (clamped 0.2–6×). Image-space geometry is
/// unchanged — only the on-screen magnification.
fn zoom_by(sh: &Rc<RefCell<Shared>>, weak: &slint::Weak<AnnotateWindow>, factor: f32) {
    {
        let mut s = sh.borrow_mut();
        s.zoom = (s.zoom * factor).clamp(0.2, 6.0);
        s.scale = s.base_disp * s.zoom;
    }
    refresh_zoom(sh, weak);
}

/// Reset to the fit zoom (1× of the base fit scale).
fn zoom_reset(sh: &Rc<RefCell<Shared>>, weak: &slint::Weak<AnnotateWindow>) {
    {
        let mut s = sh.borrow_mut();
        s.zoom = 1.0;
        s.scale = s.base_disp;
    }
    refresh_zoom(sh, weak);
}

fn build_anno(shape: &Shape, scale: f32) -> AnnoShape {
    if shape.kind == Kind::Text {
        let (x, y) = shape.pts.first().copied().unwrap_or((0.0, 0.0));
        return AnnoShape {
            is_text: true,
            commands: SharedString::new(),
            stroke: brush(shape.color),
            width: 0.0,
            fill: transparent(),
            text: SharedString::from(shape.text.as_str()),
            text_x: x * scale,
            text_y: y * scale,
            text_size: shape.text_size * scale,
        };
    }
    let outline = shape_outline(shape);
    let (stroke, width, fill) = if outline.filled {
        (transparent(), 0.0, brush(shape.color))
    } else {
        (brush(shape.color), shape.stroke * scale, transparent())
    };
    AnnoShape {
        is_text: false,
        commands: SharedString::from(svg_commands(&outline, scale)),
        stroke,
        width,
        fill,
        text: SharedString::new(),
        text_x: 0.0,
        text_y: 0.0,
        text_size: 0.0,
    }
}

// ---- Geometry (one source of truth for preview + flatten) ------------------

#[derive(Clone, Copy)]
enum Seg {
    Move(P),
    Line(P),
    Quad(P, P),
    Cubic(P, P, P),
    Close,
}

/// A shape reduced to one path in IMAGE coordinates: stroked with the shape's
/// width (round caps and joins), or filled.
///
/// One path per shape, never several drawn in turn: where a translucent
/// shape's parts overlap (an arrow's head on its shaft) they must not blend
/// twice.
struct Outline {
    segs: Vec<Seg>,
    filled: bool,
}

/// An ellipse as four cubic Béziers.
fn oval_segs((cx, cy): P, rx: f32, ry: f32) -> Vec<Seg> {
    const K: f32 = 0.552_284_8;
    let (kx, ky) = (rx * K, ry * K);
    vec![
        Seg::Move((cx + rx, cy)),
        Seg::Cubic((cx + rx, cy + ky), (cx + kx, cy + ry), (cx, cy + ry)),
        Seg::Cubic((cx - kx, cy + ry), (cx - rx, cy + ky), (cx - rx, cy)),
        Seg::Cubic((cx - rx, cy - ky), (cx - kx, cy - ry), (cx, cy - ry)),
        Seg::Cubic((cx + kx, cy - ry), (cx + rx, cy - ky), (cx + rx, cy)),
        Seg::Close,
    ]
}

/// A pen stroke: a dot for a click, otherwise a curve through the midpoints
/// of the recorded points, which rounds off the corners a fast hand leaves
/// between pointer events.
fn freehand_outline(pts: &[P], stroke: f32) -> Outline {
    let Some(&first) = pts.first() else {
        return Outline { segs: Vec::new(), filled: false };
    };
    let reach = pts
        .iter()
        .map(|&(x, y)| (x - first.0).hypot(y - first.1))
        .fold(0.0, f32::max);
    if reach < 0.5 {
        return Outline {
            segs: oval_segs(first, stroke / 2.0, stroke / 2.0),
            filled: true,
        };
    }
    let mut segs = vec![Seg::Move(first)];
    for w in pts[1..].windows(2) {
        let (a, b) = (w[0], w[1]);
        segs.push(Seg::Quad(a, ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)));
    }
    segs.push(Seg::Line(pts[pts.len() - 1]));
    Outline { segs, filled: false }
}

/// An arrow as one filled polygon: a shaft as wide as the stroke and a solid
/// triangular head as wide as it is long. The head grows with the stroke, but
/// less than in step with it: five strokes on a thin arrow, where it has to
/// be seen at all, and little over three on a thick one, where five would
/// swallow the shaft. An arrow shorter than its head is the head alone,
/// scaled down.
fn arrow_outline(p0: P, p1: P, stroke: f32) -> Outline {
    let (dx, dy) = (p1.0 - p0.0, p1.1 - p0.1);
    let len = dx.hypot(dy);
    if len < 1e-3 {
        return Outline { segs: Vec::new(), filled: true };
    }
    let (ux, uy) = (dx / len, dy / len);
    let (nx, ny) = (-uy, ux);
    let head_len = (stroke * 3.0 + stroke.sqrt() * 4.0).min(len);
    let head_half = head_len / 2.0;
    let shaft_half = (stroke / 2.0).min(head_half);
    let neck = (p1.0 - ux * head_len, p1.1 - uy * head_len);
    let off = |p: P, d: f32| (p.0 + nx * d, p.1 + ny * d);
    let mut segs = vec![Seg::Move(off(neck, head_half)), Seg::Line(p1), Seg::Line(off(neck, -head_half))];
    if len > head_len {
        segs.extend([
            Seg::Line(off(neck, -shaft_half)),
            Seg::Line(off(p0, -shaft_half)),
            Seg::Line(off(p0, shaft_half)),
            Seg::Line(off(neck, shaft_half)),
        ]);
    }
    segs.push(Seg::Close);
    Outline { segs, filled: true }
}

fn shape_outline(shape: &Shape) -> Outline {
    let stroked = |segs| Outline { segs, filled: false };
    // Every two-point shape has both points from the moment it is begun.
    let ends = || (shape.pts[0], shape.pts[1]);
    match shape.kind {
        Kind::Pen | Kind::Highlighter => freehand_outline(&shape.pts, shape.stroke),
        Kind::Line => {
            let (a, b) = ends();
            stroked(vec![Seg::Move(a), Seg::Line(b)])
        }
        Kind::Rect => {
            let ((x0, y0), (x1, y1)) = ends();
            stroked(vec![
                Seg::Move((x0, y0)),
                Seg::Line((x1, y0)),
                Seg::Line((x1, y1)),
                Seg::Line((x0, y1)),
                Seg::Close,
            ])
        }
        Kind::Ellipse => {
            let ((x0, y0), (x1, y1)) = ends();
            stroked(oval_segs(
                ((x0 + x1) / 2.0, (y0 + y1) / 2.0),
                (x1 - x0).abs() / 2.0,
                (y1 - y0).abs() / 2.0,
            ))
        }
        Kind::Arrow => {
            let (a, b) = ends();
            arrow_outline(a, b, shape.stroke)
        }
        Kind::Text => stroked(Vec::new()),
    }
}

/// SVG `commands` string for the preview Path, in DISPLAY coordinates.
fn svg_commands(o: &Outline, scale: f32) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(o.segs.len() * 24);
    let k = scale;
    for seg in &o.segs {
        // Writing into a String cannot fail.
        let _ = match *seg {
            Seg::Move((x, y)) => write!(out, "M{:.2} {:.2} ", x * k, y * k),
            Seg::Line((x, y)) => write!(out, "L{:.2} {:.2} ", x * k, y * k),
            Seg::Quad((cx, cy), (x, y)) => {
                write!(out, "Q{:.2} {:.2} {:.2} {:.2} ", cx * k, cy * k, x * k, y * k)
            }
            Seg::Cubic((ax, ay), (bx, by), (x, y)) => write!(
                out,
                "C{:.2} {:.2} {:.2} {:.2} {:.2} {:.2} ",
                ax * k,
                ay * k,
                bx * k,
                by * k,
                x * k,
                y * k
            ),
            Seg::Close => write!(out, "Z "),
        };
    }
    out
}

/// The same outline as a tiny-skia path, in IMAGE coordinates.
fn skia_path(o: &Outline) -> Option<tiny_skia::Path> {
    let mut pb = tiny_skia::PathBuilder::new();
    for seg in &o.segs {
        match *seg {
            Seg::Move((x, y)) => pb.move_to(x, y),
            Seg::Line((x, y)) => pb.line_to(x, y),
            Seg::Quad((cx, cy), (x, y)) => pb.quad_to(cx, cy, x, y),
            Seg::Cubic((ax, ay), (bx, by), (x, y)) => pb.cubic_to(ax, ay, bx, by, x, y),
            Seg::Close => pb.close(),
        }
    }
    pb.finish()
}

/// Whether a just-finished shape is worth keeping. A click with the pen or
/// the highlighter leaves a dot; a click with a shape tool (released within
/// `slop` image px of the press) leaves nothing.
fn shape_valid(shape: &Shape, slop: f32) -> bool {
    match shape.kind {
        Kind::Pen | Kind::Highlighter => !shape.pts.is_empty(),
        Kind::Text => !shape.text.trim().is_empty(),
        _ => {
            let (x0, y0) = shape.pts[0];
            let (x1, y1) = shape.pts[1];
            (x1 - x0).hypot(y1 - y0) >= slop
        }
    }
}

// ---- Flatten ---------------------------------------------------------------

/// Bake all shapes onto a copy of `base` at full resolution.
///
/// The shapes are drawn on a transparent layer of their own, which is then
/// laid over the image. Pixels no shape touches come out exactly as they went
/// in: nothing of the snip makes the trip through premultiplied alpha and
/// back, which costs a translucent pixel some of its colour.
fn flatten(base: &image::RgbaImage, shapes: &[Rc<Shape>]) -> image::RgbaImage {
    let mut out = base.clone();
    let Some(mut layer) = tiny_skia::Pixmap::new(base.width(), base.height()) else {
        return out;
    };
    let identity = tiny_skia::Transform::identity();

    for shape in shapes {
        if shape.kind == Kind::Text {
            draw_text(&mut layer, shape);
            continue;
        }
        let outline = shape_outline(shape);
        let Some(path) = skia_path(&outline) else {
            continue;
        };
        let mut paint = tiny_skia::Paint::default();
        paint.anti_alias = true;
        let [r, g, b, a] = shape.color;
        paint.set_color_rgba8(r, g, b, a);
        if outline.filled {
            layer.fill_path(&path, &paint, tiny_skia::FillRule::Winding, identity, None);
        } else {
            let stroke = tiny_skia::Stroke {
                width: shape.stroke.max(0.5),
                line_cap: tiny_skia::LineCap::Round,
                line_join: tiny_skia::LineJoin::Round,
                ..Default::default()
            };
            layer.stroke_path(&path, &paint, &stroke, identity, None);
        }
    }

    // Source-over, the layer (premultiplied) onto the image (straight alpha).
    for (px, ink) in out.pixels_mut().zip(layer.pixels()) {
        let ia = ink.alpha();
        if ia == 0 {
            continue;
        }
        if ia == 255 {
            px.0 = [ink.red(), ink.green(), ink.blue(), 255];
            continue;
        }
        let ink_a = ia as f32 / 255.0;
        let under_a = px.0[3] as f32 / 255.0 * (1.0 - ink_a);
        let a = ink_a + under_a;
        let ink_rgb = [ink.red(), ink.green(), ink.blue()];
        for c in 0..3 {
            let v = (ink_rgb[c] as f32 / 255.0 + px.0[c] as f32 / 255.0 * under_a) / a;
            px.0[c] = (v * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        px.0[3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    out
}

// ---- Text --------------------------------------------------------------

/// Draw a text shape into the pixmap, the way the editor shows it.
///
/// The preview is a Slint `Text`, laid out by parley over fontique: the
/// system's sans-serif and its fallbacks, bold, `text_size` as the em size.
/// The same parley does the layout here, so the saved image gets the face,
/// weight, size and glyph positions the user placed — and with it fallback for
/// scripts the main face lacks, shaping for the ones that need it (Arabic,
/// Devanagari…) and bidi. Glyph outlines come from skrifa and are filled by
/// tiny-skia along with the rest of the shapes. Colour glyphs (emoji) have no
/// outline and are left out.
fn draw_text(pm: &mut tiny_skia::Pixmap, shape: &Shape) {
    use skrifa::instance::{LocationRef, NormalizedCoord, Size};
    use skrifa::outline::DrawSettings;
    use skrifa::MetadataProvider;

    if shape.text.trim().is_empty() {
        return;
    }
    let (ax, ay) = shape.pts.first().copied().unwrap_or((0.0, 0.0));
    let [r, g, b, a] = shape.color;
    let mut paint = tiny_skia::Paint {
        anti_alias: true,
        ..Default::default()
    };
    paint.set_color_rgba8(r, g, b, a);

    TEXT_LAYOUT.with(|cx| {
        let (fonts, layouts) = &mut *cx.borrow_mut();
        let mut builder = layouts.ranged_builder(fonts, &shape.text, 1.0, true);
        builder.push_default(parley::FontFamily::List(std::borrow::Cow::Borrowed(&[
            parley::FontFamilyName::Generic(parley::GenericFamily::SansSerif),
            parley::FontFamilyName::Generic(parley::GenericFamily::SystemUi),
        ])));
        builder.push_default(parley::StyleProperty::FontSize(shape.text_size.max(1.0)));
        builder.push_default(parley::StyleProperty::FontWeight(parley::FontWeight::BOLD));
        let mut layout: parley::Layout<()> = builder.build(&shape.text);
        layout.break_all_lines(None);

        for line in layout.lines() {
            for item in line.items() {
                let parley::PositionedLayoutItem::GlyphRun(glyphs) = item else {
                    continue;
                };
                let run = glyphs.run();
                let font_data = run.font();
                let Ok(font) =
                    skrifa::FontRef::from_index(font_data.data.as_ref(), font_data.index)
                else {
                    continue;
                };
                let outlines = font.outline_glyphs();
                let coords: Vec<NormalizedCoord> = run
                    .normalized_coords()
                    .iter()
                    .map(|c| NormalizedCoord::from_bits(*c))
                    .collect();
                let size = Size::new(run.font_size());
                // A face with no bold of its own gets one drawn thicker, as
                // the renderer does on screen.
                let embolden = run.synthesis().embolden().then(|| tiny_skia::Stroke {
                    width: run.font_size() / 24.0,
                    line_join: tiny_skia::LineJoin::Round,
                    ..Default::default()
                });
                for glyph in glyphs.positioned_glyphs() {
                    let Some(outline) = outlines.get(skrifa::GlyphId::new(glyph.id)) else {
                        continue;
                    };
                    let mut pen = GlyphPen {
                        path: tiny_skia::PathBuilder::new(),
                        x: ax + glyph.x,
                        y: ay + glyph.y,
                    };
                    let settings = DrawSettings::unhinted(size, LocationRef::new(&coords));
                    if outline.draw(settings, &mut pen).is_err() {
                        continue;
                    }
                    let Some(path) = pen.path.finish() else {
                        continue;
                    };
                    let identity = tiny_skia::Transform::identity();
                    pm.fill_path(&path, &paint, tiny_skia::FillRule::Winding, identity, None);
                    if let Some(stroke) = &embolden {
                        pm.stroke_path(&path, &paint, stroke, identity, None);
                    }
                }
            }
        }
    });
}

thread_local! {
    /// The font index takes a moment to build (fontconfig on Linux,
    /// DirectWrite on Windows), so it is built on the first save with text and
    /// kept for the next.
    static TEXT_LAYOUT: RefCell<(parley::FontContext, parley::LayoutContext<()>)> =
        RefCell::new((parley::FontContext::new(), parley::LayoutContext::new()));
}

/// Turns a glyph outline (font units scaled to px, y up, origin on the
/// baseline) into a tiny-skia path placed at the glyph's spot in the image.
struct GlyphPen {
    path: tiny_skia::PathBuilder,
    x: f32,
    y: f32,
}

impl skrifa::outline::OutlinePen for GlyphPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(self.x + x, self.y - y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(self.x + x, self.y - y);
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.path.quad_to(self.x + cx0, self.y - cy0, self.x + x, self.y - y);
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.path.cubic_to(
            self.x + cx0,
            self.y - cy0,
            self.x + cx1,
            self.y - cy1,
            self.x + x,
            self.y - y,
        );
    }
    fn close(&mut self) {
        self.path.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: image::Rgba<u8> = image::Rgba([255, 255, 255, 255]);

    fn text(text: &str, at: P, size: f32) -> Rc<Shape> {
        Rc::new(Shape {
            kind: Kind::Text,
            pts: vec![at],
            color: [255, 0, 0, 255],
            stroke: 0.0,
            text: text.into(),
            text_size: size,
        })
    }

    fn drawn(kind: Kind, pts: &[P], color: [u8; 4], stroke: f32) -> Rc<Shape> {
        Rc::new(Shape {
            kind,
            pts: pts.to_vec(),
            color,
            stroke,
            text: String::new(),
            text_size: 0.0,
        })
    }

    /// Bounding box of the pixels that are no longer white.
    fn inked(img: &image::RgbaImage) -> Option<(u32, u32, u32, u32)> {
        let mut bbox: Option<(u32, u32, u32, u32)> = None;
        for (x, y, px) in img.enumerate_pixels() {
            if px.0 != [255, 255, 255, 255] {
                let b = bbox.get_or_insert((x, y, x, y));
                *b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
            }
        }
        bbox
    }

    #[test]
    fn text_is_baked_where_it_was_placed() {
        let base = image::RgbaImage::from_pixel(400, 200, WHITE);
        let out = flatten(&base, &[text("Snipdeck", (50.0, 40.0), 40.0)]);
        let (l, t, r, b) = inked(&out).expect("text left no mark — no system font?");
        // The text box starts at the anchor and is one line tall (Noto Sans's
        // line is 1.36 em): the glyphs sit inside it, not above or left of the
        // point placed.
        assert!((50..60).contains(&l), "left edge {l}");
        assert!((40..60).contains(&t), "top edge {t}");
        assert!(b < 40 + 60, "bottom edge {b}");
        // Eight bold letters at 40 px run well past 100 px.
        assert!(r - l > 100, "width {}", r - l);
    }

    #[test]
    fn blank_text_leaves_the_image_alone() {
        let base = image::RgbaImage::from_pixel(64, 64, WHITE);
        let out = flatten(&base, &[text("   ", (10.0, 10.0), 20.0)]);
        assert!(inked(&out).is_none());
    }

    #[test]
    fn pixels_no_shape_touches_come_out_as_they_went_in() {
        // Translucent, and of a colour premultiplying would round away.
        let odd = image::Rgba([201, 77, 13, 3]);
        let base = image::RgbaImage::from_pixel(64, 64, odd);
        let line = drawn(Kind::Line, &[(8.0, 8.0), (56.0, 8.0)], [0, 0, 255, 255], 4.0);
        let out = flatten(&base, &[line]);
        assert_eq!(*out.get_pixel(32, 8), image::Rgba([0, 0, 255, 255]));
        assert_eq!(*out.get_pixel(32, 40), odd);
    }

    #[test]
    fn a_click_with_the_pen_leaves_a_dot() {
        let base = image::RgbaImage::from_pixel(64, 64, WHITE);
        let dot = drawn(Kind::Pen, &[(32.0, 32.0)], [0, 0, 0, 255], 10.0);
        assert!(shape_valid(&dot, 3.0));
        let out = flatten(&base, &[dot]);
        let (l, t, r, b) = inked(&out).expect("no dot");
        assert!((26..=27).contains(&l) && (26..=27).contains(&t), "from {l},{t}");
        assert!((36..=37).contains(&r) && (36..=37).contains(&b), "to {r},{b}");
    }

    #[test]
    fn a_click_with_a_shape_tool_leaves_nothing() {
        let click = drawn(Kind::Rect, &[(10.0, 10.0), (11.0, 11.0)], [0, 0, 0, 255], 4.0);
        assert!(!shape_valid(&click, 3.0));
        let drag = drawn(Kind::Rect, &[(10.0, 10.0), (30.0, 11.0)], [0, 0, 0, 255], 4.0);
        assert!(shape_valid(&drag, 3.0));
    }

    #[test]
    fn a_translucent_arrow_is_one_even_tone() {
        // Half-opaque black on white is mid grey. Where the head meets the
        // shaft it used to be drawn twice, and came out darker there.
        let base = image::RgbaImage::from_pixel(200, 80, WHITE);
        let arrow = drawn(Kind::Arrow, &[(20.0, 40.0), (180.0, 40.0)], [0, 0, 0, 128], 8.0);
        let out = flatten(&base, &[arrow]);
        let darkest = out.pixels().map(|p| p.0[0]).min().unwrap();
        assert!((125..=129).contains(&darkest), "darkest {darkest}");
        // The head is wider than the shaft and ends on the point dragged to.
        let (l, t, r, b) = inked(&out).unwrap();
        assert!((19..=21).contains(&l) && (178..=180).contains(&r), "{l}..{r}");
        assert!(b - t > 24, "head height {}", b - t);
    }

    #[test]
    fn the_preview_and_the_saved_image_share_one_outline() {
        let pen = drawn(
            Kind::Pen,
            &[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (20.0, 10.0)],
            [0, 0, 0, 255],
            2.0,
        );
        let outline = shape_outline(&pen);
        assert!(!outline.filled);
        // Display coordinates are image coordinates times the scale.
        assert_eq!(
            svg_commands(&outline, 2.0),
            "M0.00 0.00 Q20.00 0.00 20.00 10.00 Q20.00 20.00 30.00 20.00 L40.00 20.00 "
        );
        assert!(skia_path(&outline).is_some());
    }

    #[test]
    fn rgb_and_hsv_round_trip() {
        for rgb in [[255, 59, 48], [10, 132, 255], [255, 255, 255], [0, 0, 0], [90, 90, 90]] {
            let (h, s, v) = crate::color::rgb_to_hsv(rgb);
            assert_eq!(crate::color::hsv_to_rgb(h, s, v), rgb);
        }
    }
}
