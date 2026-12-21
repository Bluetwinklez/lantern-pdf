// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Edit ▸ Take a Snapshot (drag a rectangle to copy that area as an image) and Fit Visible.

use lantern::behavior::{CancelReason, Cursor, CursorIcon};
use lantern::host::PickRequest;
use lantern::pages::Fit;
use lantern::pages::ui::{GoTo, PlacedPage};
use lantern::platform::clipboard::ClipboardImage;
use lantern::print::ui::HostedPrint;
use lantern::ui::canvas::{CanvasTool, ToolAction, ToolContext, ToolPath, ToolPointer};
use lantern::ui::canvas_controls::TaskBar;
use lantern::ui::contract::Show as _;
use lantern::ui::primitives::Draw;
use lantern_pdf_render::{RenderConfig, RenderRequest, RequestKind, Tile};

use super::page_box_drag::{PageBoxDrag, page_under};
use crate::LanternPdfApp;
use crate::canvas::PageXform;

/// What was chosen in the menu under a copied area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AreaChoice {
    /// Print only this area (Acrobat's "print selected area").
    Print,
    /// Save the copied picture as a PNG file.
    Save,
}

/// The Snapshot tool, built per pass over the placed pages. A drag reports the page and the
/// rectangle in page view points; a click with no drag, or under 2 points either way, reports nothing.
pub(crate) struct SnapshotTool<'a> {
    placed: Vec<PlacedPage>,
    /// Per placed page: its unrotated view-space size.
    sizes: Vec<(usize, (f32, f32))>,
    rotation: u16,
    /// The session's drag, kept from the press to the release.
    drag: &'a mut PageBoxDrag,
    done: Option<(usize, [f32; 4])>,
}

impl<'a> SnapshotTool<'a> {
    /// A tool over `placed`, in a view turned by `rotation`, with its rectangle in `drag`; `page_size_of` gives a
    /// page's size in view points.
    pub(crate) fn new(drag: &'a mut PageBoxDrag, placed: &[PlacedPage], rotation: u16, page_size_of: impl Fn(usize) -> (f32, f32)) -> Self {
        let sizes = placed.iter().map(|p| (p.page, page_size_of(p.page))).collect();
        Self { placed: placed.to_vec(), sizes, rotation, drag, done: None }
    }

    /// The area the last release made, once.
    pub(crate) fn take_result(&mut self) -> Option<(usize, [f32; 4])> {
        self.done.take()
    }
}

impl CanvasTool for SnapshotTool<'_> {
    fn press(&mut self, pointer: &ToolPointer, _cx: &mut ToolContext<'_>) -> ToolAction {
        match page_under(&self.placed, pointer.pos) {
            Some(placed) if self.drag.press(placed, pointer.pos) => ToolAction::Claimed,
            _ => ToolAction::Ignored,
        }
    }

    fn drag(&mut self, pointer: &ToolPointer, _cx: &mut ToolContext<'_>) {
        self.drag.drag(pointer.pos);
    }

    fn release(&mut self, pointer: &ToolPointer, _cx: &mut ToolContext<'_>) {
        self.drag.drag(pointer.pos);
        let Some(scale) = self.drag.current().and_then(|(bounds, _)| self.placed.iter().find(|p| p.rect == bounds)).map(|p| p.scale as f32) else {
            self.drag.cancel();
            return;
        };
        let Some((page, rect)) = self.drag.release(2.0 * scale) else { return };
        let Some(placed) = self.placed.iter().find(|p| p.page == page) else { return };
        let Some(size) = self.sizes.iter().find(|(p, _)| *p == page).map(|(_, s)| *s) else { return };
        let xf = PageXform::of(placed, self.rotation, size);
        let (a, b) = (xf.screen_to_view(rect.left_top()), xf.screen_to_view(rect.right_bottom()));
        self.done = Some((page, [a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)]));
    }

    fn cancel(&mut self, _reason: CancelReason, _cx: &mut ToolContext<'_>) {
        self.drag.cancel();
    }

    fn paint(&self, _draw: &Draw<'_>, cx: &ToolContext<'_>) {
        self.drag.paint(cx);
    }

    fn cursor(&self, cx: &ToolContext<'_>) -> Cursor {
        if cx.pointer.is_some_and(|p| page_under(&self.placed, p.pos).is_some()) {
            Cursor::System(CursorIcon::Crosshair)
        } else {
            Cursor::System(CursorIcon::Default)
        }
    }

    fn command_form(&self) -> ToolPath {
        ToolPath::Command("the Print area and Save as image commands of the area bar")
    }
}

/// The fixed task bar under the kept area `area_pick` (page, view-space rect) with what can be done
/// with it: the choice made this pass. The outline itself is the page body's (marching ants).
pub(crate) fn area_bar(
    ui: &mut egui::Ui,
    body: &lantern::pages::ui::PageBody<'_>,
    placed: &[PlacedPage],
    area_pick: Option<(usize, [f32; 4])>,
    rotation: u16,
    page_size_of: impl Fn(usize) -> (f32, f32),
) -> Option<AreaChoice> {
    let (page, area) = area_pick?;
    let placed = placed.iter().find(|p| p.page == page)?;
    let screen = PageXform::of(placed, rotation, page_size_of(page)).view_rect(area);
    let anchor = [screen.left_top(), screen.right_top(), screen.right_bottom(), screen.left_bottom()].map(|p| body.view.to_doc(p));
    let mut choice = None;
    TaskBar::fixed(tl!("Snapshot area"), &anchor).show(ui, body.rect, |ui, _cx| {
        if lantern::ui::buttons::Button::new(tl!("Print area…")).show(ui).clicked() {
            choice = Some(AreaChoice::Print);
        }
        if lantern::ui::buttons::Button::new(tl!("Save as image…")).show(ui).clicked() {
            choice = Some(AreaChoice::Save);
        }
    });
    choice
}

impl LanternPdfApp {
    /// Finish a Snapshot drag: copy the area `view_rect` of `page`.
    pub(crate) fn finish_marquee(&mut self, ctx: &egui::Context, index: usize, done: (usize, [f32; 4])) {
        let (page, view_rect) = done;
        // The tool can outlive the tab where it was chosen.
        if self.views.get(index).map(|v| v.id).is_some_and(|id| !self.may_copy(id)) {
            return;
        }
        if let Err(e) = self.queue_snapshot_copy(ctx, index, page, view_rect, true) {
            self.notify_fmt("Couldn't take the snapshot: {e}", &[("e", &e)]);
        }
    }

    /// View ▸ Zoom ▸ Fit Visible on the current page: find where the page has ink (a quick
    /// low-resolution render) and ask the page view to bring that to the window's width. A blank
    /// page fits the width.
    pub fn fit_visible(&mut self, index: usize) -> Result<(), String> {
        let view = &self.views[index];
        let page = view.view.current;
        let doc = self.session.get(view.id).ok_or("no document")?;
        let config = RenderConfig { password: doc.password.as_deref().map(std::sync::Arc::from), ..RenderConfig::default() };
        let mut r = lantern_pdf_render::PageRenderer::new(doc.bytes.clone(), config);
        // About 800 px along the longer side is plenty to find the margins.
        let size = doc.info.pages.get(page).map_or(792.0, |p| p.width.max(p.height));
        let out =
            r.render(RenderRequest { page, kind: RequestKind::Pixels, tile: None, scale: (800.0 / size).clamp(0.1, 4.0), tag: 0, preview: false });
        if let Some(e) = out.error {
            return Err(e);
        }
        let rot = view.view.rotation % 360;
        let (w, h) = doc.info.pages.get(page).map_or((612.0, 792.0), |p| (f64::from(p.width), f64::from(p.height)));
        // The page as the view shows it: turned a quarter swaps its sides.
        let (shown_w, shown_h) = if rot == 90 || rot == 270 { (h, w) } else { (w, h) };
        let view = &mut self.views[index].view;
        match ink_bounds(out.width as usize, out.height as usize, &out.rgba) {
            Some([u0, v0, u1, v1]) => {
                // View space → the rotated view on screen.
                let rotate = |u: f32, v: f32| match rot {
                    90 => (1.0 - v, u),
                    180 => (1.0 - u, 1.0 - v),
                    270 => (v, 1.0 - u),
                    _ => (u, v),
                };
                let (a, b) = (rotate(u0, v0), rotate(u1, v1));
                let (x0, x1) = (f64::from(a.0.min(b.0)) * shown_w, f64::from(a.0.max(b.0)) * shown_w);
                let (y0, y1) = (f64::from(a.1.min(b.1)) * shown_h, f64::from(a.1.max(b.1)) * shown_h);
                view.fit = Fit::None;
                // The page view fits `rect` to its viewport in its own pass; a margin of 0 keeps its side gap.
                view.go_to = Some(GoTo::Rect { page, rect: lantern::behavior::kurbo::Rect::new(x0, y0, x1, y1), margin: 0.0 });
            }
            None => view.fit = Fit::Width,
        }
        Ok(())
    }

    /// Print ▸ Selected area: the Print dialog for only `view_rect` (page view points, y down) of
    /// `page`, sized like a page of its own (Fit to paper or Actual size).
    pub(crate) fn open_print_area(&mut self, page: usize, view_rect: [f32; 4]) {
        let Some((_, id)) = self.active_ids() else { return };
        let Some(height) = self.session.get(id).and_then(|d| d.info.pages.get(page)).map(|p| f64::from(p.height)) else { return };
        self.open_print();
        if self.dialogs.is_open::<HostedPrint>() {
            let [x0, y0, x1, y1] = view_rect.map(f64::from);
            let d = &mut self.print_draft;
            // The print crate takes the area in display space, y up.
            d.area = Some((page, [x0.min(x1), height - y0.max(y1), x0.max(x1), height - y0.min(y1)]));
            d.which = crate::print_ui::Which::Area;
            d.handling = crate::print_ui::Handling::Size;
            d.sheet = 0;
        }
    }

    /// Save the selected area as a PNG, reusing the last copy if it is still current.
    pub(crate) fn save_snapshot_image(&mut self, ctx: &egui::Context, index: usize, page: usize, rect: [f32; 4]) {
        let Some(doc) = self.views.get(index).and_then(|v| self.session.get(v.id)) else { return };
        let id = self.views[index].id;
        let stem = doc.name.trim_end_matches(".pdf").trim_end_matches(".PDF");
        let name = format!("{stem} area.png");
        let cached = self.last_snapshot.as_ref().filter(|_| self.last_snapshot_of == Some((id, doc.edit_generation(), page, rect))).cloned();
        let request = if cached.is_none() {
            match self.area_render(ctx, index, page, rect) {
                Ok(render) => Some(render),
                Err(e) => {
                    self.notify_fmt("Couldn't save the image: {e}", &[("e", &e)]);
                    return;
                }
            }
        } else {
            None
        };
        self.submit_snapshot_render(move || {
            if let Some((w, h, pixels)) = cached {
                lantern_pdf_engine::export::encode_png(w, h, &pixels)
            } else if let Some(render) = request {
                let (w, h, pixels) = render.render()?;
                lantern_pdf_engine::export::encode_png(w, h, &pixels)
            } else {
                unreachable!("the area has pixels or a render request");
            }
        }, move |app, _, _, result| {
            match result {
                Ok(png) => {
                    app.pick_first(PickRequest::save("snapshot").file_name(name).filter("PNG", &["png"]), None, move |app, _, path| {
                        match lantern::atomic::atomic_write(&path, &png) {
                            Ok(()) => app.notify_fmt("Exported to {path}", &[("path", &path.display().to_string())]),
                            Err(e) => app.notify_fmt("Couldn't write {name}: {e}", &[("name", &path.display().to_string()), ("e", &e.to_string())]),
                        }
                    });
                }
                Err(e) => app.notify_fmt("Couldn't save the image: {e}", &[("e", &e)]),
            }
        });
    }

    /// Queue an area to copy at the current zoom or minimum snapshot scale, subject to the size cap.
    /// Returns the requested pixel dimensions. The clipboard and `last_snapshot` update on completion.
    pub fn snapshot(&mut self, ctx: &egui::Context, index: usize, page: usize, rect: [f32; 4]) -> Result<(u32, u32), String> {
        self.queue_snapshot_copy(ctx, index, page, rect, false)
    }

    fn queue_snapshot_copy(
        &mut self, ctx: &egui::Context, index: usize, page: usize, rect: [f32; 4], keep_area: bool,
    ) -> Result<(u32, u32), String> {
        let id = self.views.get(index).ok_or("no document")?.id;
        let doc = self.session.get(id).ok_or("no document")?;
        if !doc.allows_copying() {
            return Err(crate::copy_refused().to_string());
        }
        let generation = doc.edit_generation();
        let render = self.area_render(ctx, index, page, rect)?;
        let dimensions = (render.tile.w, render.tile.h);
        self.cancel_text_copies();
        let job = self.submit_snapshot_render(move || {
            let (w, h, rgba) = render.render()?;
            let clipboard = ClipboardImage { width: w, height: h, rgba: rgba.to_vec() };
            Ok((clipboard, rgba))
        }, move |app, _, job, result| {
            if app.pending_snapshot_copy != Some(job) {
                return;
            }
            app.pending_snapshot_copy = None;
            if !app.session.get(id).is_some_and(|doc| doc.edit_generation() == generation && doc.allows_copying()) {
                return;
            }
            match result.and_then(|(image, rgba)| {
                app.clipboard.write_image(&image).map_err(|e| e.to_string())?;
                Ok((image.width, image.height, rgba))
            }) {
                Ok((w, h, rgba)) => {
                    app.last_snapshot = Some((w, h, std::sync::Arc::new(rgba)));
                    app.last_snapshot_of = Some((id, generation, page, rect));
                    if keep_area && app.quick_tool == crate::QuickTool::Snapshot
                        && let Some(view) = app.views.iter_mut().find(|v| v.id == id)
                    {
                        view.session.area_pick = Some((page, rect));
                    }
                    if keep_area {
                        app.notify_fmt("The selected area has been copied ({w} × {h} pixels)", &[("w", &w.to_string()), ("h", &h.to_string())]);
                    }
                }
                Err(e) => app.notify_fmt("Couldn't take the snapshot: {e}", &[("e", &e)]),
            }
        });
        self.pending_snapshot_copy = Some(job);
        Ok(dimensions)
    }

    fn submit_snapshot_render<T: Send + 'static>(
        &mut self,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        land: impl FnOnce(&mut Self, &egui::Context, u64, Result<T, String>) + Send + 'static,
    ) -> u64 {
        use crate::workflows::document_jobs::Completion;

        let job = self.next_snapshot_job;
        self.next_snapshot_job = job.wrapping_add(1);
        self.snapshot_jobs.submit(job, lantern::host::queue::Priority::VISIBLE, move |_| -> Completion {
            let result = lantern_pdf_engine::guard(work).and_then(|result| result);
            Box::new(move |app, ctx| land(app, ctx, job, result))
        });
        self.wake.wake();
        job
    }

    pub(crate) fn cancel_snapshot_copy(&mut self) {
        if let Some(job) = self.pending_snapshot_copy.take() {
            self.snapshot_jobs.reprioritize(|key, priority| (*key != job).then_some(priority));
        }
    }

    pub(crate) fn poll_snapshots(&mut self, ctx: &egui::Context) {
        #[cfg(target_arch = "wasm32")]
        self.snapshot_jobs.run_inline(1);
        while let Some(done) = self.snapshot_jobs.try_recv() {
            (done.result)(self, ctx);
            ctx.request_repaint();
        }
    }

    fn area_render(&self, ctx: &egui::Context, index: usize, page: usize, rect: [f32; 4]) -> Result<AreaRender, String> {
        let view = self.views.get(index).ok_or("no document")?;
        let doc = self.session.get(view.id).ok_or("no document")?;
        let (scale, tile) = snapshot_tile(view.render_scale(ctx.pixels_per_point()), rect)
            .ok_or_else(|| tl!("The area is too large or invalid").to_string())?;
        let config = RenderConfig { password: doc.password.as_deref().map(std::sync::Arc::from), ..RenderConfig::default() };
        Ok(AreaRender { bytes: doc.bytes.clone(), config, page, scale, tile })
    }
}

struct AreaRender {
    bytes: std::sync::Arc<Vec<u8>>,
    config: RenderConfig,
    page: usize,
    scale: f32,
    tile: Tile,
}

impl AreaRender {
    fn render(self) -> Result<(u32, u32, lantern_pdf_render::Pixels), String> {
        let mut renderer = lantern_pdf_render::PageRenderer::new(self.bytes, self.config);
        let out = renderer.render(RenderRequest {
            page: self.page, kind: RequestKind::Pixels, tile: Some(self.tile), scale: self.scale, tag: 0, preview: false,
        });
        match out.error {
            Some(e) => Err(e),
            None => Ok((out.width, out.height, out.rgba)),
        }
    }
}

/// The fewest pixels per point a snapshot is drawn at: 300 ppi, so what it copies stays readable
/// however far the page is zoomed out (#5716).
const SNAPSHOT_MIN_SCALE: f32 = 300.0 / 72.0;

/// The longest side a snapshot has, in pixels: the renderer draws at most 4096 a side in one tile
/// and cuts a larger area short, and this leaves room for rounding up.
const SNAPSHOT_MAX_SIDE: f32 = 4095.0;

/// At most 32 MB of RGBA, before the clipboard's own copy.
const SNAPSHOT_MAX_PIXELS: u64 = 8_000_000;

/// The pixels per point to draw a `width` × `height` point area at, given the `on_screen` scale:
/// the finer of that and the minimum, reduced to fit the whole area within the raster budget.
fn snapshot_scale(on_screen: f32, width: f32, height: f32) -> f32 {
    // Rounding both sides up adds at most one row and one column.
    let area_budget = SNAPSHOT_MAX_PIXELS as f64 - 2.0 * f64::from(SNAPSHOT_MAX_SIDE) - 3.0;
    let by_area = (area_budget / (f64::from(width) * f64::from(height))).sqrt() as f32;
    on_screen.max(SNAPSHOT_MIN_SCALE).min(400.0).min(SNAPSHOT_MAX_SIDE / width.max(height).max(1.0)).min(by_area)
}

fn snapshot_tile(on_screen: f32, rect: [f32; 4]) -> Option<(f32, Tile)> {
    let (width, height) = (rect[2] - rect[0], rect[3] - rect[1]);
    if !rect.iter().all(|v| v.is_finite()) || !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return None;
    }
    let scale = snapshot_scale(on_screen, width, height);
    if scale < 0.01 {
        return None; // The renderer would increase the scale and crop the selection.
    }
    let tile = Tile {
        x: (rect[0] * scale).floor().max(0.0) as u32,
        y: (rect[1] * scale).floor().max(0.0) as u32,
        w: (width * scale).ceil().max(1.0) as u32,
        h: (height * scale).ceil().max(1.0) as u32,
    };
    (u64::from(tile.w) * u64::from(tile.h) <= SNAPSHOT_MAX_PIXELS).then_some((scale, tile))
}

/// The normalised bounds [u0, v0, u1, v1] of the pixels that aren't (near) white, if any.
pub(crate) fn ink_bounds(w: usize, h: usize, rgba: &[u8]) -> Option<[f32; 4]> {
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return None;
    }
    let ink = |p: &[u8]| p[3] > 16 && (p[0] < 240 || p[1] < 240 || p[2] < 240);
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for (y, row) in rgba.chunks_exact(w * 4).take(h).enumerate() {
        for (x, p) in row.as_chunks::<4>().0.iter().enumerate() {
            if ink(p) {
                x0 = x0.min(x);
                x1 = x1.max(x + 1);
                y0 = y0.min(y);
                y1 = y1.max(y + 1);
            }
        }
    }
    (x1 > x0 && y1 > y0).then(|| [x0 as f32 / w as f32, y0 as f32 / h as f32, x1 as f32 / w as f32, y1 as f32 / h as f32])
}

#[cfg(test)]
mod tests {
    use super::{SNAPSHOT_MAX_SIDE, SNAPSHOT_MIN_SCALE, snapshot_scale};

    #[test]
    fn a_snapshot_is_drawn_at_the_finer_of_the_zoom_and_the_minimum() {
        assert_eq!(snapshot_scale(0.5, 100.0, 100.0), SNAPSHOT_MIN_SCALE, "zoomed out");
        assert_eq!(snapshot_scale(SNAPSHOT_MIN_SCALE, 100.0, 100.0), SNAPSHOT_MIN_SCALE);
        assert_eq!(snapshot_scale(8.0, 100.0, 100.0), 8.0, "zoomed in further, it keeps the detail on screen");
    }

    #[test]
    fn a_snapshot_stays_within_what_the_renderer_draws_at_once() {
        // Past 983 pt a side, 300 ppi is more than one tile holds.
        for (on_screen, w, h) in [(1.0, 2384.0, 3370.0), (1.0, 3370.0, 100.0), (8.0, 1000.0, 1000.0), (8.0, 14_400.0, 14_400.0)] {
            let scale = snapshot_scale(on_screen, w, h);
            let side = (w * scale).ceil().max((h * scale).ceil());
            assert!(side <= SNAPSHOT_MAX_SIDE + 1.0, "{on_screen} on {w} × {h}: {side} pixels");
        }
    }

    #[test]
    fn an_over_cap_snapshot_clamps_the_entire_selection() {
        let (_, square) = super::snapshot_tile(32.0, [0.0, 0.0, 2000.0, 2000.0]).unwrap();
        assert_eq!(square.w, square.h);
        assert!(square.w < SNAPSHOT_MAX_SIDE as u32);
        assert!(u64::from(square.w) * u64::from(square.h) <= super::SNAPSHOT_MAX_PIXELS);

        let (_, strip) = super::snapshot_tile(32.0, [0.0, 0.0, 2000.0, 100.0]).unwrap();
        assert!(strip.w.abs_diff(4095) <= 1);
        assert!((strip.w as f32 / strip.h as f32 - 20.0).abs() < 0.1);
    }
    #[test]
    fn ink_bounds_finds_the_marked_area() {
        let (w, h) = (10, 20);
        let mut px = vec![255u8; w * h * 4];
        for (x, y) in [(2, 5), (7, 15)] {
            px[(y * w + x) * 4] = 0;
        }
        assert_eq!(super::ink_bounds(w, h, &px), Some([0.2, 0.25, 0.8, 0.8]));
        assert_eq!(super::ink_bounds(w, h, &vec![255u8; w * h * 4]), None);
    }
}
