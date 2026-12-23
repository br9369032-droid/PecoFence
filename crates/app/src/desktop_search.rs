//! 桌面常驻搜索框: the glass capsule that stays on the desktop and searches the files and
//! folders on it. The capsule is drawn by DirectComposition like a fence (a crop of the
//! blurred wallpaper, the theme's glass fill and rim), with the results unfolding inside
//! the same plate, so the box and its list are one piece of glass. The typing itself is
//! done by an EDIT control in an invisible popup, as in the note editor (`note_edit`): the
//! control keeps the keyboard, the input method, the clipboard and undo, and this window
//! draws the text, the selection, the caret and the word being composed. The control is
//! moved so that its own caret, which the input method's window follows, is where the
//! capsule draws one.
//!
//! The window is registered with the desktop anchor like a fence, so it sits in the
//! desktop layer, hides with the fences on a double-click and rises for a Peek. While it
//! has the keyboard it is the anchor's hover-front window, so the anchor does not sink it
//! under the program it was clicked over; losing the keyboard ends that and collapses the
//! results. The capsule's edge ring is its drag grip (the SizeAll cursor, the rim lit
//! while the pointer rests there): dragging it moves the capsule and letting go reports
//! the place for the App to remember. Inside the ring is the typing area (the IBeam
//! cursor): a press places the caret and a drag selects, never moves the capsule.

use crate::anchor::AnchorCell;
use crate::commands::{Command, CommandQueue, WM_APP_SET_VISIBLE};
use crate::fence_window::{BackdropSets, FenceContext};
use crate::icons::{IconCache, Lookup};
use crate::notice;
use crate::shadow::{ShadowStyle, ShadowWindow};
use pecofence_core::IconKey;
use pecofence_platform::window::{
    self, ClassOptions, StandardCursor, Window, WindowBuilder, WindowClass, style,
};
use pecofence_platform::{HWND, RECT, desktop, dwm, edit, ime, monitors, msg};
use pecofence_render::motion::Motion;
use pecofence_render::theme::{font_icons, font_text, with_alpha};
use pecofence_render::{
    BitmapCache, ColorF, ContainerVisual, DesktopWindowTarget, FontWeight, Image, Panel,
    ParagraphAlignment, Rect, RenderStack, RoundedRect, TextAlignment, TextFormat, TextLayout,
    Theme, ThemeMode, WordWrapping,
};
use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use windows_core::Result;

const CLASS: &str = "PecoFence.DesktopSearch";
const INPUT_CLASS: &str = "PecoFence.DesktopSearchInput";
/// Posted by the invisible EDIT after a message that can change its text, selection,
/// caret or composition.
const WM_INPUT_CHANGED: u32 = msg::WM_APP + 0x62;
const TIMER_BLINK: usize = 1;
/// The EDIT lost the keyboard: taken up a moment later, once a click on the capsule
/// itself (which takes the foreground from the EDIT first) has had its say.
const TIMER_BLUR: usize = 2;
/// Ending the hover-front place was asked while the anchor was busy (see
/// `try_with_cell`): asked again a moment later, once it is free.
const TIMER_HOVER_END: usize = 3;
const VK_UP: u32 = 0x26;
const VK_DOWN: u32 = 0x28;
const VK_N: u32 = 0x4E;
const VK_P: u32 = 0x50;

/// The capsule's size in DIPs: the box alone; the results unfold below it.
pub const WIDTH_DIP: f32 = 420.0;
pub const HEIGHT_DIP: f32 = 44.0;
/// One result row's height in DIPs.
const ROW_H: f32 = 44.0;
/// Where the first result row starts: the capsule, a hairline, a little air.
const ROWS_TOP: f32 = HEIGHT_DIP + 4.0;
const ROWS_BOTTOM_PAD: f32 = 4.0;
/// Where the typed text starts (the magnifier's room) and the room the × takes.
const TEXT_X: f32 = 42.0;
const CLEAR_W: f32 = 40.0;
/// A press that moves further than this (DIPs) drags the capsule instead of clicking it.
const DRAG_THRESHOLD_DIP: f32 = 4.0;
/// The capsule's edge ring (DIPs, round ends included): the drag grip. Inside
/// it is the typing area, where a press places the caret and a drag selects.
const EDGE_DIP: f32 = 7.0;
/// The result rows' icon size in DIPs.
const ICON_DIP: f32 = 20.0;

thread_local! {
    static CAPSULE_CLASS: RefCell<Option<WindowClass>> = const { RefCell::new(None) };
    static INPUT_WINDOW_CLASS: RefCell<Option<WindowClass>> = const { RefCell::new(None) };
    /// The one capsule there is, for the EDIT's key handler (a plain function pointer).
    static ACTIVE: RefCell<Option<Rc<RefCell<View>>>> = const { RefCell::new(None) };
}

/// One result as the capsule draws it.
#[derive(Clone)]
pub struct Row {
    pub name: String,
    /// Char-index ranges of `name` the query matched (the accent colour).
    pub ranges: Vec<Range<usize>>,
    /// The folder holding it, in full; fitted to the row when drawn.
    pub detail: String,
    pub path: PathBuf,
    pub icon_key: IconKey,
    pub icon_only: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PressKind {
    /// Inside the edge ring: typing (caret, selection).
    Capsule,
    /// On the edge ring: dragging the capsule itself.
    Edge,
    Clear,
    Row(usize),
}

struct Press {
    kind: PressKind,
    /// Where the press went down, screen px.
    at: (i32, i32),
    /// The capsule's rect and resting top when the press went down.
    rect: RECT,
    base_top: i32,
    dragging: bool,
    was_focused: bool,
    /// Where a typing press put the caret (UTF-16 units): a drag from there
    /// selects up to the pointer.
    anchor_units: usize,
}

struct Input {
    window: Window,
    edit: edit::EditControl,
}

struct View {
    panel: Panel,
    stack: Rc<RenderStack>,
    root: ContainerVisual,
    motion: Rc<Motion>,
    shadow: ShadowWindow,
    theme: Theme,
    backdrops: Rc<BackdropSets>,
    icons: Rc<RefCell<IconCache>>,
    bitmaps: Rc<RefCell<BitmapCache>>,
    anchor: AnchorCell,
    queue: CommandQueue,
    capsule: HWND,
    input: Option<Input>,
    dpi: u32,
    /// The window's rect on screen (px), as last applied or about to be.
    rect: RECT,
    /// The capsule's top when no results unfold (px): unfolding may shift the window up
    /// to keep the rows in the work area, collapsing puts it back here.
    base_top: i32,
    rows: Vec<Row>,
    selected: usize,
    hover: Option<usize>,
    hover_clear: bool,
    /// The pointer rests on the edge ring: the rim lights up as the drag grip.
    hover_edge: bool,
    /// The EDIT's text, selection (UTF-16 units, ordered), the selection's anchored end
    /// and the word being composed, as last read from the control.
    text: String,
    sel_first: usize,
    sel_last: usize,
    anchor_units: usize,
    composition: String,
    /// The text the App was last told of (`Command::DesktopSearchChanged`).
    last_told: String,
    /// How far the typed text is scrolled left (DIPs) and where the caret stands in the
    /// capsule (DIPs from its left edge), from the last draw.
    scroll_dip: f32,
    caret_dip_x: f32,
    focused: bool,
    caret_on: bool,
    /// Where the EDIT was last moved to within its popup (px).
    placed: (i32, i32),
    press: Option<Press>,
    /// The window in front when the capsule took the keyboard, to give it back on Esc.
    front_before: Option<HWND>,
    /// Shown on the desktop (not hidden with the fences).
    visible: bool,
    /// A result row's icon is still being extracted.
    pending_icons: bool,
    backdrop_crop: Option<Rc<Image>>,
    backdrop_rect: Option<(i32, i32, i32, i32)>,
    backdrop_key: String,
    input_format: TextFormat,
    glyph_format: TextFormat,
    clear_format: TextFormat,
    name_format: TextFormat,
    detail_format: TextFormat,
}

impl View {
    fn scale(&self) -> f32 {
        self.dpi.max(96) as f32 / 96.0
    }

    fn height_dip(&self) -> f32 {
        if self.rows.is_empty() {
            HEIGHT_DIP
        } else {
            ROWS_TOP + self.rows.len() as f32 * ROW_H + ROWS_BOTTOM_PAD
        }
    }

    fn radius_dip(&self) -> f32 {
        if self.rows.is_empty() {
            HEIGHT_DIP / 2.0
        } else {
            self.theme.corner_radius.clamp(14.0, HEIGHT_DIP / 2.0)
        }
    }

    fn edit_hwnd(&self) -> Option<HWND> {
        self.input.as_ref().map(|i| i.edit.hwnd())
    }

    /// The window's rect for the rows it holds now: the capsule's width and place, taller
    /// with results, shifted up when the rows would leave the work area below.
    fn wanted_rect(&self) -> RECT {
        let scale = self.scale();
        let w = (WIDTH_DIP * scale).round() as i32;
        let h = (self.height_dip() * scale).round() as i32;
        let mut top = self.base_top;
        if !self.rows.is_empty() {
            let cx = self.rect.left + w / 2;
            let cy = self.base_top + (HEIGHT_DIP * scale / 2.0) as i32;
            let work = monitors::enumerate()
                .into_iter()
                .find(|m| {
                    cx >= m.bounds.left
                        && cx < m.bounds.right
                        && cy >= m.bounds.top
                        && cy < m.bounds.bottom
                })
                .or_else(|| monitors::enumerate().into_iter().find(|m| m.primary));
            if let Some(m) = work {
                top = top.min(m.work_area.bottom - h).max(m.work_area.top);
            }
        }
        RECT {
            left: self.rect.left,
            top,
            right: self.rect.left + w,
            bottom: top + h,
        }
    }

    /// Re-crops the wallpaper under the capsule when its rect changed (the fences' way:
    /// the acrylic set's crop for where the window stands).
    fn update_backdrop(&mut self) {
        let r = self.rect;
        let want = (r.left, r.top, r.right - r.left, r.bottom - r.top);
        if self.backdrop_rect == Some(want) {
            return;
        }
        let set = &self.backdrops.acrylic;
        let (cx, cy) = (r.left + want.2 / 2, r.top + want.3 / 2);
        let hit = set
            .iter()
            .find(|b| cx >= b.left && cx < b.left + b.width && cy >= b.top && cy < b.top + b.height)
            .or_else(|| set.first());
        self.backdrop_crop =
            hit.map(|b| Rc::new(b.crop_screen_rect(r.left, r.top, want.2, want.3)));
        self.backdrop_rect = Some(want);
        self.bitmaps.borrow_mut().remove(&self.backdrop_key);
    }

    /// The typed text as drawn: what stands before the composition, the composition
    /// itself (underlined) and what stands after it. With nothing composing the whole
    /// text is the first part.
    fn drawn_parts(&self) -> (String, String, String) {
        if self.composition.is_empty() {
            return (self.text.clone(), String::new(), String::new());
        }
        (
            utf16_prefix(&self.text, self.sel_first),
            self.composition.clone(),
            utf16_suffix(&self.text, self.sel_last),
        )
    }

    /// False on device loss (the caller recreates the surface and draws again).
    fn draw(&mut self) -> bool {
        self.update_backdrop();
        // The rows' icons, asked for now so a Pending one is on its way.
        let icon_px = (ICON_DIP * self.scale()).round().max(1.0) as u32;
        let mut row_icons: Vec<Option<Rc<Image>>> = Vec::with_capacity(self.rows.len());
        let mut pending = false;
        {
            let mut icons = self.icons.borrow_mut();
            for row in &self.rows {
                match icons.get(&row.icon_key, &row.path, icon_px, self.dpi, row.icon_only) {
                    Lookup::Ready(image) => row_icons.push(image),
                    Lookup::Pending => {
                        pending = true;
                        row_icons.push(None);
                    }
                }
            }
        }
        self.pending_icons = pending;
        // The typed text's scroll: the caret stays in sight.
        let (before, comp, after) = self.drawn_parts();
        let room_right = WIDTH_DIP
            - if self.text.is_empty() && comp.is_empty() {
                16.0
            } else {
                CLEAR_W + 4.0
            };
        let caret_text_x = if comp.is_empty() {
            // The caret stands at the selection's active (unanchored) end.
            let active = if self.anchor_units == self.sel_first {
                self.sel_last
            } else {
                self.sel_first
            };
            measure(&self.input_format, &utf16_prefix(&self.text, active))
        } else {
            measure(&self.input_format, &before) + measure(&self.input_format, &comp)
        };
        let total = measure(&self.input_format, &before)
            + measure(&self.input_format, &comp)
            + measure(&self.input_format, &after);
        if total <= room_right - TEXT_X {
            self.scroll_dip = 0.0;
        } else {
            if TEXT_X + caret_text_x - self.scroll_dip > room_right {
                self.scroll_dip = TEXT_X + caret_text_x - room_right;
            }
            if TEXT_X + caret_text_x - self.scroll_dip < TEXT_X {
                self.scroll_dip = caret_text_x;
            }
            self.scroll_dip = self
                .scroll_dip
                .clamp(0.0, (total - (room_right - TEXT_X)).max(0.0));
        }
        self.caret_dip_x = TEXT_X + caret_text_x - self.scroll_dip;
        let theme = match &self.backdrop_crop {
            Some(crop) if self.theme.liquid_glass => self.theme.over_glass(crop),
            _ => self.theme,
        };
        let crop = self.backdrop_crop.clone();
        let bitmaps = self.bitmaps.clone();
        let backdrop_key = self.backdrop_key.clone();
        // What the draw reads, borrowed field by field so the panel can be borrowed
        // for the draw itself.
        let state = DrawState {
            radius: self.radius_dip(),
            text: &self.text,
            sel_first: self.sel_first,
            sel_last: self.sel_last,
            scroll_dip: self.scroll_dip,
            caret_dip_x: self.caret_dip_x,
            focused: self.focused,
            caret_on: self.caret_on,
            hover: self.hover,
            hover_clear: self.hover_clear,
            hover_edge: self.hover_edge,
            selected: self.selected,
            rows: &self.rows,
            icons: self.icons.clone(),
            scale: self.scale(),
            input_format: &self.input_format,
            glyph_format: &self.glyph_format,
            clear_format: &self.clear_format,
            name_format: &self.name_format,
            detail_format: &self.detail_format,
        };
        let drawn = self.panel.draw_ex(self.dpi, |s, clip, w, h| {
            draw_capsule(
                s,
                clip,
                w,
                h,
                &theme,
                crop.as_deref(),
                &bitmaps,
                &backdrop_key,
                &state,
                &row_icons,
                (&before, &comp, &after),
                room_right,
            )
        });
        !matches!(drawn, Ok(false))
    }

    fn redraw(&mut self) -> bool {
        self.draw() || (self.panel.recreate(&self.stack).is_ok() && self.draw())
    }
}

/// The capsule on the desktop; dropping it takes it away.
pub struct DesktopSearch {
    window: Window,
    _target: DesktopWindowTarget,
    view: Rc<RefCell<View>>,
}

impl DesktopSearch {
    /// Makes the capsule at `rect` (screen px, the capsule alone) on a monitor of `dpi`,
    /// shown without taking the keyboard. The caller registers it with the anchor.
    pub fn create(ctx: &FenceContext, rect: RECT, dpi: u32) -> Result<Self> {
        register_classes()?;
        let view: Rc<RefCell<Option<Rc<RefCell<View>>>>> = Rc::new(RefCell::new(None));
        let handler_view = view.clone();
        let window = CAPSULE_CLASS.with(|c| {
            let c = c.borrow();
            let class = c.as_ref().ok_or_else(windows_core::Error::empty)?;
            WindowBuilder::new(class)
                .title(pecofence_core::i18n::text("搜索桌面文件"))
                .style(style::POPUP | style::CLIPCHILDREN)
                .ex_style(style::EX_TOOLWINDOW | style::EX_NOREDIRECTIONBITMAP)
                .bounds(
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                )
                .create(Box::new(move |hwnd, m, wparam, lparam| {
                    let view = handler_view.borrow().clone()?;
                    handle(hwnd, m, wparam, lparam, &view)
                }))
        })?;
        let hwnd = window.hwnd();
        let _ = dwm::set_corner_preference(hwnd, dwm::CornerPreference::DoNotRound);
        let _ = dwm::set_border_color_none(hwnd);
        let _ =
            dwm::set_immersive_dark_mode(hwnd, matches!(ctx.theme.borrow().mode, ThemeMode::Dark));
        let target = ctx.stack.create_target(hwnd)?;
        let root = ctx.stack.compositor.create_container_visual();
        target.set_root(&root);
        let mut panel = Panel::new(&ctx.stack)?;
        panel.resize(rect.right - rect.left, rect.bottom - rect.top)?;
        root.children().insert_at_top(&panel.visual);
        let mut shadow = ShadowWindow::create(&ctx.shadow_class, ctx.shadow_style.get())?;
        shadow.update(rect, dpi);
        let locale = notice::locale();
        let centred = |f: TextFormat| {
            f.with_alignment(TextAlignment::Center)
                .with_paragraph_alignment(ParagraphAlignment::Center)
                .with_word_wrapping(WordWrapping::NoWrap)
        };
        let leading = |f: TextFormat| {
            f.with_alignment(TextAlignment::Leading)
                .with_paragraph_alignment(ParagraphAlignment::Center)
                .with_word_wrapping(WordWrapping::NoWrap)
        };
        let shared = Rc::new(RefCell::new(View {
            panel,
            stack: ctx.stack.clone(),
            root,
            motion: ctx.motion.clone(),
            shadow,
            theme: *ctx.theme.borrow(),
            backdrops: ctx.backdrops.borrow().clone(),
            icons: ctx.icons.clone(),
            bitmaps: ctx.bitmaps.clone(),
            anchor: ctx.anchor.clone(),
            queue: ctx.queue.clone(),
            capsule: hwnd,
            input: None,
            dpi,
            rect,
            base_top: rect.top,
            rows: Vec::new(),
            selected: 0,
            hover: None,
            hover_clear: false,
            hover_edge: false,
            text: String::new(),
            sel_first: 0,
            sel_last: 0,
            anchor_units: 0,
            composition: String::new(),
            last_told: String::new(),
            scroll_dip: 0.0,
            caret_dip_x: TEXT_X,
            focused: false,
            caret_on: true,
            placed: (0, 0),
            press: None,
            front_before: None,
            visible: true,
            pending_icons: false,
            backdrop_crop: None,
            backdrop_rect: None,
            backdrop_key: format!("backdrop:desktop-search:{:x}", hwnd.0 as isize),
            input_format: leading(TextFormat::with_locale(
                font_text(),
                14.0,
                FontWeight::NORMAL,
                locale,
            )?),
            glyph_format: centred(TextFormat::with_locale(
                font_icons(),
                16.0,
                FontWeight::NORMAL,
                locale,
            )?),
            clear_format: centred(TextFormat::with_locale(
                font_icons(),
                12.0,
                FontWeight::NORMAL,
                locale,
            )?),
            name_format: leading(TextFormat::with_locale(
                font_text(),
                14.0,
                FontWeight::NORMAL,
                locale,
            )?),
            detail_format: leading(TextFormat::with_locale(
                font_text(),
                11.5,
                FontWeight::NORMAL,
                locale,
            )?),
        }));
        *view.borrow_mut() = Some(shared.clone());
        ACTIVE.with(|a| *a.borrow_mut() = Some(shared.clone()));
        // The invisible EDIT popup, over the capsule's place, hidden until the capsule
        // takes the keyboard.
        let input = match make_input(
            &shared,
            rect,
            dpi,
            ctx.theme.borrow().mode == ThemeMode::Dark,
        ) {
            Ok(input) => input,
            Err(e) => {
                ACTIVE.with(|a| *a.borrow_mut() = None);
                return Err(e);
            }
        };
        shared.borrow_mut().input = Some(input);
        apply_geometry(&shared);
        shared.borrow_mut().redraw();
        window.show_no_activate();
        let shadow = shared.borrow().shadow.hwnd();
        desktop::show_no_activate(shadow);
        let _ = desktop::insert_after(shadow, hwnd);
        tracing::info!(at = ?(rect.left, rect.top), dpi, "desktop search capsule made");
        Ok(Self {
            window,
            _target: target,
            view: shared,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.window.hwnd()
    }

    pub fn shadow_hwnd(&self) -> HWND {
        self.view.borrow().shadow.hwnd()
    }

    /// The results to unfold under the capsule (none: it collapses to the box alone),
    /// with `selected` highlighted.
    pub fn set_rows(&self, rows: Vec<Row>, selected: usize) {
        {
            let mut v = self.view.borrow_mut();
            v.selected = selected.min(rows.len().saturating_sub(1));
            v.rows = rows;
            v.hover = None;
        }
        apply_geometry(&self.view);
        self.view.borrow_mut().redraw();
    }

    /// The highlighted result moves (the rows stay).
    pub fn set_selected(&self, selected: usize) {
        let mut v = self.view.borrow_mut();
        if v.selected != selected && selected < v.rows.len() {
            v.selected = selected;
            v.redraw();
        }
    }

    /// The box empties and the results collapse; the keyboard stays where it is.
    pub fn clear_query(&self) {
        let edit = {
            let mut v = self.view.borrow_mut();
            v.text.clear();
            v.last_told.clear();
            v.sel_first = 0;
            v.sel_last = 0;
            v.anchor_units = 0;
            v.composition.clear();
            v.rows.clear();
            v.selected = 0;
            v.hover = None;
            v.scroll_dip = 0.0;
            v.input.as_ref().map(|i| i.edit.handle())
        };
        if let Some(edit) = edit {
            edit.set_text("");
        }
        apply_geometry(&self.view);
        self.view.borrow_mut().redraw();
        place_caret(&self.view);
    }

    /// The capsule gives the keyboard up: the results collapse and it sinks back into
    /// the desktop layer. `restore_front` hands the foreground back to the window that
    /// had it before the capsule (Esc); an opened result brings its own window instead.
    pub fn blur(&self, restore_front: bool) {
        blur_view(&self.view, restore_front);
    }

    /// Shown or hidden with the fences (the anchor's `WM_APP_SET_VISIBLE` does the same).
    pub fn set_shown(&self, shown: bool) {
        set_visible(&self.view, shown);
    }

    /// The theme, the wallpaper or the shadow changed: the capsule follows the fences.
    pub fn set_visuals(&self, theme: Theme, backdrops: Rc<BackdropSets>, shadow: ShadowStyle) {
        {
            let mut v = self.view.borrow_mut();
            v.theme = theme;
            v.backdrops = backdrops;
            v.backdrop_rect = None;
            v.shadow.set_style(shadow);
            let rect = v.rect;
            let dpi = v.dpi;
            v.shadow.update(rect, dpi);
        }
        let _ =
            dwm::set_immersive_dark_mode(self.window.hwnd(), matches!(theme.mode, ThemeMode::Dark));
        self.view.borrow_mut().redraw();
    }

    /// The capsule's place is set from the configuration again (a display change).
    pub fn set_place(&self, rect: RECT, dpi: u32) {
        {
            let mut v = self.view.borrow_mut();
            v.dpi = dpi;
            v.rect.left = rect.left;
            v.rect.right = rect.right;
            v.base_top = rect.top;
        }
        apply_geometry(&self.view);
        self.view.borrow_mut().redraw();
        place_caret(&self.view);
    }

    /// The render stack was rebuilt (device loss): a surface of the new device.
    pub fn recreate(&self, stack: Rc<RenderStack>) {
        let mut v = self.view.borrow_mut();
        v.stack = stack.clone();
        let _ = v.panel.recreate(&stack);
        v.backdrop_rect = None;
        v.redraw();
    }

    /// Icons the rows waited for have arrived: draw again when any was pending.
    pub fn redraw_icons(&self) {
        let mut v = self.view.borrow_mut();
        if v.pending_icons && !v.rows.is_empty() {
            v.redraw();
        }
    }

    /// The `IconCache::draw_key`s the rows draw, so the icon prune keeps them.
    pub fn needed_icons(&self, icons: &IconCache, out: &mut HashSet<String>) {
        let v = self.view.borrow();
        let icon_px = (ICON_DIP * v.scale()).round().max(1.0) as u32;
        for row in &v.rows {
            out.insert(icons.draw_key(&row.icon_key, icon_px));
        }
    }
}

impl Drop for DesktopSearch {
    fn drop(&mut self) {
        ACTIVE.with(|a| {
            let mut a = a.borrow_mut();
            if a.as_ref().is_some_and(|v| Rc::ptr_eq(v, &self.view)) {
                *a = None;
            }
        });
        // Nothing of the view stays borrowed across the window calls below:
        // destroying the EDIT can send its kill-focus notification back here.
        let (input, shadow) = {
            let mut v = self.view.borrow_mut();
            v.bitmaps.borrow_mut().remove(&v.backdrop_key);
            (v.input.take(), v.shadow.hwnd())
        };
        if let Some(input) = input {
            drop(input.edit);
            drop(input.window);
        }
        desktop::hide_window(shadow);
        self.window.hide();
        tracing::info!("desktop search capsule taken away");
    }
}

fn register_classes() -> Result<()> {
    CAPSULE_CLASS.with(|c| -> Result<()> {
        if c.borrow().is_none() {
            *c.borrow_mut() = Some(WindowClass::register(CLASS, ClassOptions::default())?);
        }
        Ok(())
    })?;
    INPUT_WINDOW_CLASS.with(|c| -> Result<()> {
        if c.borrow().is_none() {
            *c.borrow_mut() = Some(WindowClass::register(INPUT_CLASS, ClassOptions::default())?);
        }
        Ok(())
    })
}

/// The invisible popup with the EDIT in it, over the capsule's rect.
fn make_input(view: &Rc<RefCell<View>>, rect: RECT, dpi: u32, dark: bool) -> Result<Input> {
    let handler_view = view.clone();
    let window = INPUT_WINDOW_CLASS.with(|c| {
        let c = c.borrow();
        let class = c.as_ref().ok_or_else(windows_core::Error::empty)?;
        WindowBuilder::new(class)
            .title("desktop search")
            .style(style::POPUP)
            .ex_style(
                style::EX_TOOLWINDOW
                    | style::EX_TOPMOST
                    | style::EX_LAYERED
                    | style::EX_TRANSPARENT,
            )
            .bounds(
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
            )
            .create(Box::new(move |hwnd, m, wparam, lparam| {
                handle_input(hwnd, m, wparam, lparam, &handler_view)
            }))
    })?;
    window::set_layered_alpha(window.hwnd(), 0);
    let edit = edit::EditControl::create(
        window.hwnd(),
        rect.right - rect.left,
        rect.bottom - rect.top,
        dpi,
        14.0,
        "",
        dark,
        on_key,
    )?;
    edit.set_margins(0);
    edit.set_limit(256);
    edit.notify_changes(WM_INPUT_CHANGED);
    Ok(Input { window, edit })
}

/// The EDIT's keys the capsule takes for itself; the rest is the control's (typing, the
/// caret, the clipboard). While the input method composes a word, Enter, Esc and the
/// arrows are the input method's (confirm, cancel, pick a candidate), never the list's.
fn on_key(vk: u32) -> bool {
    let Some(view) = ACTIVE.with(|a| a.borrow().clone()) else {
        return false;
    };
    let (edit_hwnd, queue) = {
        let Ok(v) = view.try_borrow() else {
            return false;
        };
        (v.edit_hwnd(), v.queue.clone())
    };
    if matches!(vk, msg::VK_RETURN | msg::VK_ESCAPE | VK_UP | VK_DOWN)
        && edit_hwnd.is_some_and(ime::composing)
    {
        return false;
    }
    let ctrl = window::key_down(msg::VK_CONTROL) && !window::key_down(msg::VK_MENU);
    let cmd = match vk {
        k if k == msg::VK_RETURN && ctrl => Command::DesktopSearchOpenFolder,
        k if k == msg::VK_RETURN => Command::DesktopSearchOpen,
        k if k == msg::VK_ESCAPE => Command::DesktopSearchEscape,
        VK_UP => Command::DesktopSearchStep(-1),
        VK_DOWN => Command::DesktopSearchStep(1),
        VK_P if ctrl => Command::DesktopSearchStep(-1),
        VK_N if ctrl => Command::DesktopSearchStep(1),
        _ => return false,
    };
    queue.push(cmd);
    true
}

/// The capsule window's messages.
fn handle(
    hwnd: HWND,
    m: u32,
    wparam: usize,
    lparam: isize,
    view: &Rc<RefCell<View>>,
) -> Option<isize> {
    match m {
        WM_APP_SET_VISIBLE => {
            set_visible(view, wparam != 0);
            Some(1)
        }
        msg::WM_MOUSEMOVE => {
            let (x, y) = dip_point(view, lparam);
            let (press, hovered, hover_changed) = {
                let mut v = view.try_borrow_mut().ok()?;
                let hover = row_at(&v, x, y);
                let hover_clear = clear_at(&v, x, y);
                let hover_edge = !hover_clear && edge_at(x, y);
                let hover_changed =
                    hover != v.hover || hover_clear != v.hover_clear || hover_edge != v.hover_edge;
                let hovered = (hover != v.hover).then_some(hover).flatten();
                v.hover = hover;
                v.hover_clear = hover_clear;
                v.hover_edge = hover_edge;
                (
                    v.press
                        .as_ref()
                        .map(|p| (p.at, p.rect, p.base_top, p.kind, p.anchor_units)),
                    hovered.map(|row| (row, v.queue.clone())),
                    hover_changed,
                )
            };
            if let Some((row, queue)) = hovered {
                queue.push(Command::DesktopSearchHover(row));
            }
            window::track_mouse_leave(hwnd);
            if let Some((at, rect, base_top, kind, anchor_units)) = press {
                if kind == PressKind::Capsule {
                    // A typing drag selects from where the press put the caret.
                    select_to_pointer(view, anchor_units, x);
                    return Some(0);
                }
                let pt = window::cursor_pos();
                let scale = view.borrow().scale();
                let moved = (pt.x - at.0).abs() as f32 > DRAG_THRESHOLD_DIP * scale
                    || (pt.y - at.1).abs() as f32 > DRAG_THRESHOLD_DIP * scale;
                if kind == PressKind::Edge
                    && (moved || view.borrow().press.as_ref().is_some_and(|p| p.dragging))
                {
                    {
                        let mut v = view.borrow_mut();
                        if let Some(p) = v.press.as_mut() {
                            p.dragging = true;
                        }
                        v.rect.left = rect.left + (pt.x - at.0);
                        v.rect.right = rect.right + (pt.x - at.0);
                        v.base_top = base_top + (pt.y - at.1);
                    }
                    apply_geometry(view);
                    view.borrow_mut().redraw();
                    place_caret(view);
                    return Some(0);
                }
            }
            if hover_changed {
                view.borrow_mut().redraw();
            }
            Some(0)
        }
        msg::WM_MOUSELEAVE => {
            if let Ok(mut v) = view.try_borrow_mut()
                && (v.hover.is_some() || v.hover_clear || v.hover_edge)
            {
                v.hover = None;
                v.hover_clear = false;
                v.hover_edge = false;
                v.redraw();
            }
            Some(0)
        }
        msg::WM_LBUTTONDOWN => {
            let (x, y) = dip_point(view, lparam);
            let pt = window::cursor_pos();
            let mut v = view.try_borrow_mut().ok()?;
            let kind = if let Some(row) = row_at(&v, x, y) {
                PressKind::Row(row)
            } else if clear_at(&v, x, y) {
                PressKind::Clear
            } else if edge_at(x, y) {
                PressKind::Edge
            } else {
                PressKind::Capsule
            };
            v.press = Some(Press {
                kind,
                at: (pt.x, pt.y),
                rect: v.rect,
                base_top: v.base_top,
                dragging: false,
                was_focused: v.focused,
                anchor_units: 0,
            });
            drop(v);
            window::set_capture(hwnd);
            match kind {
                PressKind::Edge => {
                    // Up out of the desktop layer for the press (and the drag
                    // it may become); the release lets it sink back unless it
                    // already had the keyboard.
                    raise_front(view);
                }
                PressKind::Capsule => {
                    // Typing: the keyboard and the caret go where the press
                    // landed, and a drag from there selects.
                    focus_view(view);
                    let anchor_units = caret_to_click(view, x);
                    if let Ok(mut v) = view.try_borrow_mut()
                        && let Some(p) = v.press.as_mut()
                    {
                        p.anchor_units = anchor_units;
                    }
                }
                _ => {}
            }
            Some(0)
        }
        msg::WM_LBUTTONUP => {
            let (x, y) = dip_point(view, lparam);
            let press = view.try_borrow_mut().ok()?.press.take();
            window::release_capture();
            let Some(press) = press else {
                return Some(0);
            };
            let queue = view.borrow().queue.clone();
            if press.dragging {
                let rect = {
                    let v = view.borrow();
                    RECT {
                        left: v.rect.left,
                        top: v.base_top,
                        right: v.rect.right,
                        bottom: v.base_top + (HEIGHT_DIP * v.scale()).round() as i32,
                    }
                };
                tracing::info!(to = ?(rect.left, rect.top), "desktop search capsule dragged");
                queue.push(Command::DesktopSearchMoved { rect });
                if press.was_focused {
                    focus_view(view);
                } else {
                    // The press raised it; back into the desktop layer it goes.
                    let anchor = view.borrow().anchor.clone();
                    end_hover_front(&anchor, hwnd);
                }
                return Some(0);
            }
            match press.kind {
                PressKind::Row(row) => {
                    if row_at(&view.borrow(), x, y) == Some(row) {
                        queue.push(Command::DesktopSearchOpenRow(row));
                    }
                }
                PressKind::Clear => {
                    if clear_at(&view.borrow(), x, y) {
                        clear_text(view);
                        focus_view(view);
                    }
                }
                PressKind::Capsule => {
                    // The press already focused and placed the caret, and a
                    // drag selected; the release leaves both as they stand.
                }
                PressKind::Edge => {
                    // A click on the grip that never became a drag: the
                    // keyboard stays where it was.
                    if press.was_focused {
                        focus_view(view);
                    } else {
                        let anchor = view.borrow().anchor.clone();
                        end_hover_front(&anchor, hwnd);
                    }
                }
            }
            Some(0)
        }
        msg::WM_RBUTTONUP => {
            let (x, y) = dip_point(view, lparam);
            if y < HEIGHT_DIP && x >= TEXT_X - 8.0 {
                focus_view(view);
                let pt = window::cursor_pos();
                let edit = view.borrow().input.as_ref().map(|i| i.edit.handle());
                if let Some(edit) = edit {
                    edit.context_menu(pt.x, pt.y);
                }
                return Some(0);
            }
            None
        }
        msg::WM_SETCURSOR => {
            // From the pointer itself, not the last hover: the edge ring is
            // the drag grip (SizeAll), the inside types (IBeam), a row and
            // the × are clicked (Hand).
            let cursor = match view.try_borrow() {
                Ok(v) => {
                    let pt = window::cursor_pos();
                    let scale = v.scale();
                    let x = (pt.x - v.rect.left) as f32 / scale;
                    let y = (pt.y - v.rect.top) as f32 / scale;
                    if row_at(&v, x, y).is_some() || clear_at(&v, x, y) {
                        StandardCursor::Hand
                    } else if edge_at(x, y) {
                        StandardCursor::SizeAll
                    } else {
                        StandardCursor::IBeam
                    }
                }
                Err(_) => StandardCursor::IBeam,
            };
            window::set_standard_cursor(cursor);
            Some(1)
        }
        msg::WM_TIMER if wparam == TIMER_BLINK => {
            let focused = {
                let mut v = view.try_borrow_mut().ok()?;
                v.caret_on = !v.caret_on;
                v.redraw();
                v.focused
            };
            // A Peek ending sinks the capsule with the fences; while it keeps the
            // keyboard it rises again here (the anchor refuses while a Peek is open,
            // and the capsule is topmost then anyway).
            if focused && !desktop::is_topmost(hwnd) {
                raise_front(view);
            }
            Some(0)
        }
        msg::WM_TIMER if wparam == TIMER_BLUR => {
            window::kill_timer(hwnd, TIMER_BLUR);
            let ours = {
                let Ok(v) = view.try_borrow() else {
                    window::set_timer(hwnd, TIMER_BLUR, 60);
                    return Some(0);
                };
                let front = desktop::foreground_window();
                front == hwnd
                    || v.input.as_ref().is_some_and(|i| front == i.window.hwnd())
                    || v.press.is_some()
                    || !v.focused
            };
            if !ours {
                blur_view(view, false);
            }
            Some(0)
        }
        msg::WM_TIMER if wparam == TIMER_HOVER_END => {
            window::kill_timer(hwnd, TIMER_HOVER_END);
            match view.try_borrow() {
                Ok(v) => {
                    let anchor = v.anchor.clone();
                    drop(v);
                    end_hover_front(&anchor, hwnd);
                }
                // The view is mid-change; ask again once it is free.
                Err(_) => window::set_timer(hwnd, TIMER_HOVER_END, 60),
            }
            Some(0)
        }
        msg::WM_KILLFOCUS => {
            if view.try_borrow().is_ok_and(|v| v.focused) {
                window::set_timer(hwnd, TIMER_BLUR, 60);
            }
            None
        }
        msg::WM_DPICHANGED => {
            let dpi = msg::lo_u16(wparam).max(96);
            {
                let mut v = view.try_borrow_mut().ok()?;
                if v.dpi != dpi {
                    tracing::info!(from = v.dpi, to = dpi, "desktop search capsule DPI changed");
                    v.dpi = dpi;
                    if let Some(input) = v.input.as_mut() {
                        input.edit.set_font(font_text(), 14.0, dpi);
                    }
                }
            }
            apply_geometry(view);
            view.borrow_mut().redraw();
            place_caret(view);
            Some(0)
        }
        _ => None,
    }
}

/// The invisible popup's messages: the EDIT's notifications.
fn handle_input(
    _hwnd: HWND,
    m: u32,
    wparam: usize,
    _lparam: isize,
    view: &Rc<RefCell<View>>,
) -> Option<isize> {
    match m {
        WM_INPUT_CHANGED => {
            sync_from_edit(view);
            Some(0)
        }
        msg::WM_COMMAND if msg::hi_u16(wparam) == edit::EN_SETFOCUS => {
            {
                let mut v = view.try_borrow_mut().ok()?;
                v.focused = true;
                v.caret_on = true;
                v.redraw();
            }
            raise_front(view);
            start_blink(view);
            Some(0)
        }
        msg::WM_COMMAND if msg::hi_u16(wparam) == edit::EN_KILLFOCUS => {
            // Sent while the EDIT is destroyed too; the view may be borrowed
            // by whoever is taking the capsule away, and then there is
            // nothing left to blur.
            if let Ok(v) = view.try_borrow() {
                window::set_timer(v.capsule, TIMER_BLUR, 60);
            }
            Some(0)
        }
        edit::WM_CTLCOLOREDIT_MSG => view
            .try_borrow()
            .ok()
            .and_then(|v| v.input.as_ref().map(|i| i.edit.ctl_color(wparam))),
        msg::WM_DESTROY => Some(0),
        _ => None,
    }
}

/// The pointer's place in the capsule, DIPs from its top-left.
fn dip_point(view: &Rc<RefCell<View>>, lparam: isize) -> (f32, f32) {
    // A message re-entered while the view is borrowed: the handler's own
    // `try_borrow_mut` turns it away; the scale only has to not panic here.
    let scale = view.try_borrow().map_or(1.0, |v| v.scale());
    (
        msg::lo_i16(lparam) as f32 / scale,
        msg::hi_i16(lparam) as f32 / scale,
    )
}

fn row_at(v: &View, x: f32, y: f32) -> Option<usize> {
    if !(0.0..WIDTH_DIP).contains(&x) || y < ROWS_TOP {
        return None;
    }
    let row = ((y - ROWS_TOP) / ROW_H) as usize;
    (row < v.rows.len()).then_some(row)
}

/// On the capsule's edge ring (DIPs from its top-left): within `EDGE_DIP` of
/// any side of the capsule band, round ends included. The results below the
/// band are not part of the ring.
fn edge_at(x: f32, y: f32) -> bool {
    (0.0..WIDTH_DIP).contains(&x)
        && (0.0..HEIGHT_DIP).contains(&y)
        && (x < EDGE_DIP || x >= WIDTH_DIP - EDGE_DIP || y < EDGE_DIP || y >= HEIGHT_DIP - EDGE_DIP)
}

fn clear_at(v: &View, x: f32, y: f32) -> bool {
    (!v.text.is_empty() || !v.composition.is_empty())
        && x >= WIDTH_DIP - CLEAR_W
        && x < WIDTH_DIP
        && (0.0..HEIGHT_DIP).contains(&y)
}

/// The window, its shadow, its panel and the invisible popup take the rect the view
/// wants. Nothing of the view stays borrowed across the window calls: they send messages
/// back here.
fn apply_geometry(view: &Rc<RefCell<View>>) {
    let (rect, capsule, input_hwnd) = {
        let mut v = view.borrow_mut();
        v.rect = v.wanted_rect();
        let (w, h) = (v.rect.right - v.rect.left, v.rect.bottom - v.rect.top);
        let _ = v.panel.resize(w, h);
        let radius = v.radius_dip() * v.scale();
        let _ = v.motion.clip_rounded(&v.root, w as f32, h as f32, radius);
        let rect = v.rect;
        let dpi = v.dpi;
        v.shadow.update(rect, dpi);
        (rect, v.capsule, v.input.as_ref().map(|i| i.window.hwnd()))
    };
    let _ = window::set_window_bounds(
        capsule,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    );
    if let Some(input) = input_hwnd {
        let _ = window::set_window_bounds(
            input,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
        );
    }
}

/// What `try_with_cell` found.
#[derive(Debug, PartialEq, Eq)]
enum CellAccess<R> {
    Done(R),
    Empty,
    /// The cell is borrowed already: the caller is running inside a call its
    /// holder made (the anchor hiding the fences sends `WM_APP_SET_VISIBLE`
    /// synchronously, and the capsule's handler runs before that borrow ends).
    Busy,
}

/// Runs `f` on the cell's value if it is free, never panicking on a borrow
/// already held. The anchor's own callbacks take the same care
/// (`try_borrow_mut` in `anchor.rs`): a plain `borrow_mut` here panicked on
/// every double-click hide, when `set_fences_hidden` held the anchor and the
/// capsule's hide handler asked it to end the hover-front place.
fn try_with_cell<T, R>(cell: &RefCell<Option<T>>, f: impl FnOnce(&mut T) -> R) -> CellAccess<R> {
    match cell.try_borrow_mut() {
        Err(_) => CellAccess::Busy,
        Ok(mut guard) => match guard.as_mut() {
            Some(value) => CellAccess::Done(f(value)),
            None => CellAccess::Empty,
        },
    }
}

/// Ends the capsule's hover-front place, or asks again shortly when the
/// anchor is busy: the hide that made it busy ends the place itself after
/// its loop, and the retry then finds nothing to do.
fn end_hover_front(anchor: &AnchorCell, capsule: HWND) {
    if matches!(
        try_with_cell(anchor, |a| a.end_hover_front(capsule)),
        CellAccess::Busy
    ) {
        tracing::debug!(
            "desktop search capsule: the anchor is busy; ending the hover-front place shortly"
        );
        window::set_timer(capsule, TIMER_HOVER_END, 60);
    }
}

/// The capsule is the anchor's hover-front window while it has the keyboard.
/// While the anchor is busy the raise is skipped; the caret blink asks again
/// while the capsule keeps the keyboard.
fn raise_front(view: &Rc<RefCell<View>>) {
    let (anchor, capsule) = {
        let v = view.borrow();
        (v.anchor.clone(), v.capsule)
    };
    if matches!(
        try_with_cell(&anchor, |a| a.raise_hover_front(capsule)),
        CellAccess::Busy
    ) {
        tracing::debug!("desktop search capsule: the anchor is busy; not raised for now");
    }
}

fn start_blink(view: &Rc<RefCell<View>>) {
    if let Some(ms) = edit::caret_blink_ms() {
        window::set_timer(view.borrow().capsule, TIMER_BLINK, ms);
    }
}

fn focus_view(view: &Rc<RefCell<View>>) {
    if !view.borrow().visible {
        return;
    }
    let (input_hwnd, edit) = {
        let mut v = view.borrow_mut();
        let front = desktop::foreground_window();
        if !front.0.is_null()
            && front != v.capsule
            && v.input.as_ref().is_none_or(|i| front != i.window.hwnd())
        {
            v.front_before = Some(front);
        }
        v.focused = true;
        v.caret_on = true;
        (
            v.input.as_ref().map(|i| i.window.hwnd()),
            v.input.as_ref().map(|i| i.edit.handle()),
        )
    };
    if let Some(input) = input_hwnd {
        window::show_normal(input);
        window::bring_to_front(input);
    }
    if let Some(edit) = edit {
        edit.focus();
    }
    raise_front(view);
    start_blink(view);
    view.borrow_mut().redraw();
    place_caret(view);
    // The results a blur collapsed come back for the text still in the box.
    let (text, queue) = {
        let v = view.borrow();
        (v.text.clone(), v.queue.clone())
    };
    if !text.is_empty() {
        queue.push(Command::DesktopSearchChanged(text));
    }
}

fn blur_view(view: &Rc<RefCell<View>>, restore_front: bool) {
    let (capsule, input_hwnd, edit_hwnd, front_before, anchor) = {
        let mut v = view.borrow_mut();
        v.focused = false;
        v.composition.clear();
        v.rows.clear();
        v.selected = 0;
        v.hover = None;
        v.hover_clear = false;
        v.hover_edge = false;
        (
            v.capsule,
            v.input.as_ref().map(|i| i.window.hwnd()),
            v.edit_hwnd(),
            v.front_before.take(),
            v.anchor.clone(),
        )
    };
    if let Some(edit) = edit_hwnd {
        ime::cancel_composition(edit);
    }
    window::kill_timer(capsule, TIMER_BLINK);
    window::kill_timer(capsule, TIMER_BLUR);
    end_hover_front(&anchor, capsule);
    apply_geometry(view);
    view.borrow_mut().redraw();
    if let Some(input) = input_hwnd {
        desktop::hide_window(input);
    }
    if restore_front
        && let Some(front) = front_before
        && desktop::is_window(front)
        && desktop::is_visible(front)
    {
        window::bring_to_front(front);
    }
}

/// Shown or hidden with the fences: hiding collapses the results, drops the composition
/// and gives the keyboard up; showing never takes it.
fn set_visible(view: &Rc<RefCell<View>>, shown: bool) {
    if shown {
        let (capsule, shadow) = {
            let mut v = view.borrow_mut();
            v.visible = true;
            (v.capsule, v.shadow.hwnd())
        };
        apply_geometry(view);
        view.borrow_mut().redraw();
        desktop::show_no_activate(capsule);
        desktop::show_no_activate(shadow);
        let _ = desktop::insert_after(shadow, capsule);
        tracing::debug!("desktop search capsule shown with the fences");
    } else {
        blur_view(view, false);
        let (capsule, shadow) = {
            let mut v = view.borrow_mut();
            v.visible = false;
            // A press still down (or a drag) ends with the hide: its release
            // must not focus, drag or open a row on the hidden capsule.
            v.press = None;
            (v.capsule, v.shadow.hwnd())
        };
        window::release_capture();
        desktop::hide_window(shadow);
        desktop::hide_window(capsule);
        tracing::debug!("desktop search capsule hidden with the fences");
    }
}

/// The × was clicked: the box empties (the App hears of it through the EDIT's change).
fn clear_text(view: &Rc<RefCell<View>>) {
    let edit = view.borrow().input.as_ref().map(|i| i.edit.handle());
    if let Some(edit) = edit {
        edit.set_text("");
    }
    sync_from_edit(view);
}

/// Reads the EDIT's text, selection and composition; tells the App when the text changed
/// and draws the box as it stands now.
fn sync_from_edit(view: &Rc<RefCell<View>>) {
    let (handle, edit_hwnd) = {
        let v = view.borrow();
        (v.input.as_ref().map(|i| i.edit.handle()), v.edit_hwnd())
    };
    let Some(handle) = handle else {
        return;
    };
    let text = handle.text();
    let (first, last) = handle.selection();
    let composition = edit_hwnd.map(ime::composition_string).unwrap_or_default();
    let changed = {
        let mut v = view.borrow_mut();
        // The control tells the selection's two ends in order; the caret is at the end
        // that moved (the note editor's reading).
        if first == last || last != v.anchor_units {
            v.anchor_units = first;
        }
        v.text = text.clone();
        v.sel_first = first;
        v.sel_last = last;
        v.composition = composition;
        v.caret_on = true;
        if v.last_told != text {
            v.last_told = text.clone();
            Some((text, v.queue.clone()))
        } else {
            None
        }
    };
    if let Some((text, queue)) = changed {
        tracing::debug!(chars = text.chars().count(), "desktop search text changed");
        queue.push(Command::DesktopSearchChanged(text));
    }
    start_blink(view);
    view.borrow_mut().redraw();
    place_caret(view);
}

/// The invisible EDIT moves so that its own caret is where the capsule draws one: the
/// input method's candidate window stands there.
fn place_caret(view: &Rc<RefCell<View>>) {
    let (handle, input_hwnd, rect, caret_dip_x, scale, focused) = {
        let v = view.borrow();
        (
            v.input.as_ref().map(|i| i.edit.handle()),
            v.input.as_ref().map(|i| i.window.hwnd()),
            v.rect,
            v.caret_dip_x,
            v.scale(),
            v.focused,
        )
    };
    let (Some(handle), Some(input)) = (handle, input_hwnd) else {
        return;
    };
    if !focused {
        return;
    }
    let Some((cx, cy)) = handle.caret_pos() else {
        return;
    };
    let origin = window::window_rect(input);
    let want_x = rect.left + (caret_dip_x * scale).round() as i32;
    let want_y = rect.top + (12.0 * scale).round() as i32;
    let to = (want_x - origin.left - cx, want_y - origin.top - cy);
    let changed = {
        let mut v = view.borrow_mut();
        v.placed != to && {
            v.placed = to;
            true
        }
    };
    if changed {
        handle.move_to(to.0, to.1);
    }
}

/// A click in the text: the caret goes to the character nearest the click.
/// The UTF-16 offset in `text` nearest `at` DIPs from its start.
fn nearest_units(text: &str, format: &TextFormat, at: f32) -> usize {
    let mut units = 0usize;
    let mut best = (0usize, f32::MAX);
    let mut prefix = String::new();
    for c in text.chars() {
        let w = measure(format, &prefix);
        if (w - at).abs() < best.1 {
            best = (units, (w - at).abs());
        }
        prefix.push(c);
        units += c.len_utf16();
    }
    let w = measure(format, &prefix);
    if (w - at).abs() < best.1 {
        best = (units, (w - at).abs());
    }
    best.0
}

/// The caret goes where the click landed in the text; returns that place
/// (UTF-16 units), the anchor a selection drag extends from.
fn caret_to_click(view: &Rc<RefCell<View>>, x_dip: f32) -> usize {
    let (text, format, scroll, edit) = {
        let v = view.borrow();
        (
            v.text.clone(),
            v.input_format.clone(),
            v.scroll_dip,
            v.input.as_ref().map(|i| i.edit.handle()),
        )
    };
    let units = nearest_units(&text, &format, x_dip - TEXT_X + scroll);
    if let Some(edit) = edit {
        edit.select(units, units);
        sync_from_edit(view);
    }
    units
}

/// A typing drag: the selection runs from the press's caret to the pointer.
fn select_to_pointer(view: &Rc<RefCell<View>>, anchor_units: usize, x_dip: f32) {
    let (text, format, scroll, edit) = {
        let v = view.borrow();
        (
            v.text.clone(),
            v.input_format.clone(),
            v.scroll_dip,
            v.input.as_ref().map(|i| i.edit.handle()),
        )
    };
    let Some(edit) = edit else {
        return;
    };
    let units = nearest_units(&text, &format, x_dip - TEXT_X + scroll);
    edit.select(anchor_units, units);
    sync_from_edit(view);
}

/// `text` up to UTF-16 offset `units`.
fn utf16_prefix(text: &str, units: usize) -> String {
    let mut seen = 0;
    let mut out = String::new();
    for c in text.chars() {
        if seen >= units {
            break;
        }
        out.push(c);
        seen += c.len_utf16();
    }
    out
}

/// `text` from UTF-16 offset `units` on.
fn utf16_suffix(text: &str, units: usize) -> String {
    let mut seen = 0;
    for (i, c) in text.char_indices() {
        if seen >= units {
            return text[i..].to_string();
        }
        seen += c.len_utf16();
    }
    String::new()
}

fn measure(format: &TextFormat, text: &str) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    TextLayout::new(text, format, 10_000.0, 100.0)
        .map(|l| l.metrics().width_including_trailing_whitespace)
        .unwrap_or(0.0)
}

/// A path fitted to `room` DIPs by dropping whole folders from the middle
/// (`C:\…\Desktop\报告`), as the Peek search fits them.
fn fit_path(path: &str, room: f32, format: &TextFormat) -> String {
    if measure(format, path) <= room {
        return path.to_string();
    }
    let parts: Vec<&str> = path.split('\\').collect();
    let head = if path.starts_with(r"\\") { 3 } else { 1 };
    if parts.len() < head + 2 {
        return pecofence_render::text::fit_width(path, format, room);
    }
    let shown = |last: usize| {
        format!(
            "{}\\…\\{}",
            parts[..head].join("\\"),
            parts[parts.len() - last..].join("\\")
        )
    };
    let mut last = 1;
    while head + last + 1 < parts.len() && measure(format, &shown(last + 1)) <= room {
        last += 1;
    }
    let fitted = shown(last);
    if measure(format, &fitted) <= room {
        fitted
    } else {
        pecofence_render::text::fit_width(&fitted, format, room)
    }
}

/// What one draw of the capsule reads.
struct DrawState<'a> {
    radius: f32,
    text: &'a str,
    sel_first: usize,
    sel_last: usize,
    scroll_dip: f32,
    caret_dip_x: f32,
    focused: bool,
    caret_on: bool,
    hover: Option<usize>,
    hover_clear: bool,
    hover_edge: bool,
    selected: usize,
    rows: &'a [Row],
    icons: Rc<RefCell<IconCache>>,
    scale: f32,
    input_format: &'a TextFormat,
    glyph_format: &'a TextFormat,
    clear_format: &'a TextFormat,
    name_format: &'a TextFormat,
    detail_format: &'a TextFormat,
}

/// The whole capsule: glass plate, magnifier, the typed text with its selection,
/// composition and caret, the ×, and the result rows under a hairline.
#[allow(clippy::too_many_arguments)]
fn draw_capsule(
    s: &pecofence_render::DrawingSession<'_>,
    clip: &pecofence_render::Clip<'_>,
    w: f32,
    h: f32,
    theme: &Theme,
    crop: Option<&Image>,
    bitmaps: &Rc<RefCell<BitmapCache>>,
    backdrop_key: &str,
    d: &DrawState<'_>,
    row_icons: &[Option<Rc<Image>>],
    parts: (&str, &str, &str),
    room_right: f32,
) -> Result<()> {
    let (before, comp, after) = parts;
    s.clear(ColorF {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    });
    let plate = Rect::new(0.0, 0.0, w, h);
    let radius = d.radius;
    let shape = RoundedRect::uniform(plate, radius);
    match crop {
        Some(image) if image.width > 0 && image.height > 0 => {
            let bitmap = bitmaps.borrow_mut().get_or_upload(s, backdrop_key, image)?;
            s.draw_bitmap(&bitmap, &plate, 1.0);
            // Liquid Glass's own fill is near-clear (its refraction does the work); the
            // capsule degrades to the same crop under a translucent pane.
            let fill = if theme.liquid_glass {
                ColorF {
                    a: 0.45,
                    ..theme.solid_fill
                }
            } else {
                theme.glass_layer_fill
            };
            s.fill_rounded_rect(&shape, &s.create_solid_brush(fill)?);
        }
        _ => {
            s.fill_rounded_rect(
                &shape,
                &s.create_solid_brush(with_alpha(theme.solid_fill, 0.94))?,
            );
        }
    }
    // The rim: one hairline of the theme's stroke inside the edge. While the
    // pointer rests on the edge ring it takes a wash of the accent, the only
    // sign that the ring is the drag grip (no dots, no button).
    let inset = Rect::new(0.5, 0.5, w - 0.5, h - 0.5);
    let (rim, rim_width) = if d.hover_edge {
        (with_alpha(theme.accent, 0.55), 1.5)
    } else {
        (theme.stroke, 1.0)
    };
    s.draw_rounded_rect(
        &RoundedRect::uniform(inset, radius),
        &s.create_solid_brush(rim)?,
        rim_width,
    );
    // The magnifier.
    s.draw_text(
        "\u{E721}",
        d.glyph_format,
        &Rect::new(8.0, 0.0, TEXT_X, HEIGHT_DIP),
        &s.create_solid_brush(theme.text_secondary)?,
    );
    // The typed text, clipped to its room.
    let text_room = Rect::new(TEXT_X, 0.0, room_right, HEIGHT_DIP);
    clip.scoped(&text_room, || {
        if before.is_empty() && comp.is_empty() && after.is_empty() {
            s.draw_text(
                pecofence_core::i18n::text("搜索桌面文件"),
                d.input_format,
                &text_room,
                &s.create_solid_brush(theme.text_tertiary)?,
            );
            return Ok(());
        }
        let x0 = TEXT_X - d.scroll_dip;
        let before_w = measure(d.input_format, before);
        let comp_w = measure(d.input_format, comp);
        // The selection's wash, under the text.
        if comp.is_empty() && d.sel_first != d.sel_last {
            let head = utf16_prefix(d.text, d.sel_first);
            let whole = utf16_prefix(d.text, d.sel_last);
            let sel_x = x0 + measure(d.input_format, &head);
            let sel_w = measure(d.input_format, &whole[head.len()..]);
            s.fill_rect(
                &Rect::new(sel_x, 10.0, sel_x + sel_w, HEIGHT_DIP - 10.0),
                &s.create_solid_brush(theme.selection_fill)?,
            );
        }
        let ink = s.create_solid_brush(theme.text_primary)?;
        let line = |text: &str, x: f32| {
            if !text.is_empty() {
                s.draw_text(
                    text,
                    d.input_format,
                    &Rect::new(x, 0.0, x + measure(d.input_format, text) + 8.0, HEIGHT_DIP),
                    &ink,
                );
            }
        };
        line(before, x0);
        line(comp, x0 + before_w);
        line(after, x0 + before_w + comp_w);
        // The composition's underline.
        if !comp.is_empty() {
            s.fill_rect(
                &Rect::new(
                    x0 + before_w,
                    HEIGHT_DIP - 9.0,
                    x0 + before_w + comp_w,
                    HEIGHT_DIP - 8.0,
                ),
                &ink,
            );
        }
        Ok(())
    })?;
    // The caret.
    if d.focused && d.caret_on {
        s.fill_rect(
            &Rect::new(d.caret_dip_x, 11.0, d.caret_dip_x + 1.2, HEIGHT_DIP - 11.0),
            &s.create_solid_brush(theme.text_primary)?,
        );
    }
    // The ×, while there is text to clear.
    if !d.text.is_empty() || !comp.is_empty() {
        let clear = Rect::new(w - CLEAR_W, 4.0, w - 4.0, HEIGHT_DIP - 4.0);
        if d.hover_clear {
            s.fill_rounded_rect(
                &RoundedRect::uniform(clear, (HEIGHT_DIP - 8.0) / 2.0),
                &s.create_solid_brush(theme.subtle_hover)?,
            );
        }
        s.draw_text(
            "\u{E711}",
            d.clear_format,
            &clear,
            &s.create_solid_brush(theme.text_secondary)?,
        );
    }
    if d.rows.is_empty() {
        return Ok(());
    }
    // A hairline between the box and its results, and nothing else: one plate.
    s.fill_rect(
        &Rect::new(16.0, HEIGHT_DIP, w - 16.0, HEIGHT_DIP + 1.0),
        &s.create_solid_brush(theme.divider)?,
    );
    for (i, row) in d.rows.iter().enumerate() {
        let y = ROWS_TOP + i as f32 * ROW_H;
        if i == d.selected || d.hover == Some(i) {
            let fill = if i == d.selected {
                theme.selection_fill
            } else {
                theme.subtle_hover
            };
            s.fill_rounded_rect(
                &RoundedRect::uniform(Rect::new(6.0, y + 2.0, w - 6.0, y + ROW_H - 2.0), 8.0),
                &s.create_solid_brush(fill)?,
            );
        }
        // The icon, or its place while it is extracted.
        let icon_rect = Rect::new(
            16.0,
            y + (ROW_H - ICON_DIP) / 2.0,
            16.0 + ICON_DIP,
            y + (ROW_H + ICON_DIP) / 2.0,
        );
        match row_icons.get(i).and_then(|icon| icon.as_ref()) {
            Some(image) => {
                // The upload is keyed by the icon cache's own draw key, as in a fence,
                // so the icon prune keeps exactly what the rows draw.
                let draw_key = {
                    let icons = d.icons.borrow();
                    let icon_px = (ICON_DIP * d.scale).round().max(1.0) as u32;
                    icons.draw_key(&row.icon_key, icon_px)
                };
                let bitmap = bitmaps.borrow_mut().get_or_upload(s, &draw_key, image)?;
                s.draw_bitmap(&bitmap, &icon_rect, 1.0);
            }
            None => {
                s.fill_rounded_rect(
                    &RoundedRect::uniform(icon_rect, 4.0),
                    &s.create_solid_brush(with_alpha(theme.control_strong, 0.3))?,
                );
            }
        }
        let text_x = 16.0 + ICON_DIP + 10.0;
        let room = w - text_x - 14.0;
        // The name, its matched characters in the accent colour.
        let fitted = pecofence_render::text::fit_width(&row.name, d.name_format, room);
        let fitted_chars = fitted.chars().count();
        let mut x = text_x;
        for (run, highlighted) in name_runs(&fitted, &row.ranges, fitted_chars) {
            let run_w = measure(d.name_format, &run);
            let ink = if highlighted {
                theme.accent
            } else {
                theme.text_primary
            };
            s.draw_text(
                &run,
                d.name_format,
                &Rect::new(x, y + 2.0, x + run_w + 8.0, y + 24.0),
                &s.create_solid_brush(ink)?,
            );
            x += run_w;
        }
        // The folder holding it, small.
        let detail = fit_path(&row.detail, room, d.detail_format);
        s.draw_text(
            &detail,
            d.detail_format,
            &Rect::new(text_x, y + 23.0, text_x + room, y + ROW_H - 2.0),
            &s.create_solid_brush(theme.text_secondary)?,
        );
    }
    Ok(())
}

/// `name` split into runs by the matched char ranges (clamped to the fitted name; a
/// trailing ellipsis from fitting is never highlighted).
fn name_runs(name: &str, ranges: &[Range<usize>], fitted_chars: usize) -> Vec<(String, bool)> {
    let chars: Vec<char> = name.chars().collect();
    let limit = if name.ends_with('…') {
        fitted_chars.saturating_sub(1)
    } else {
        fitted_chars
    };
    let mut runs: Vec<(String, bool)> = Vec::new();
    for (i, c) in chars.iter().enumerate() {
        let highlighted = i < limit && ranges.iter().any(|r| r.contains(&i));
        match runs.last_mut() {
            Some((text, flag)) if *flag == highlighted => text.push(*c),
            _ => runs.push((c.to_string(), highlighted)),
        }
    }
    if runs.is_empty() {
        runs.push((String::new(), false));
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::{
        CellAccess, EDGE_DIP, HEIGHT_DIP, WIDTH_DIP, edge_at, fit_path, name_runs, nearest_units,
        try_with_cell, utf16_prefix, utf16_suffix,
    };
    use pecofence_render::theme::font_text;
    use pecofence_render::{FontWeight, TextFormat};
    use std::cell::RefCell;

    #[test]
    fn anchor_access_while_borrowed_is_busy_not_a_panic() {
        // The double-click hide: the anchor is borrowed while it sends the
        // capsule its hide message, and the capsule's handler asks the
        // anchor to end its hover-front place from inside that call. A plain
        // `borrow_mut` panicked there ("RefCell already borrowed").
        let cell: RefCell<Option<i32>> = RefCell::new(Some(1));
        let held = cell.borrow_mut();
        assert_eq!(try_with_cell(&cell, |value| *value += 1), CellAccess::Busy);
        drop(held);
        // Once free, the deferred ask runs; an empty cell is its own answer.
        assert_eq!(
            try_with_cell(&cell, |value| *value += 1),
            CellAccess::Done(())
        );
        assert_eq!(*cell.borrow(), Some(2));
        let empty: RefCell<Option<i32>> = RefCell::new(None);
        assert_eq!(try_with_cell(&empty, |_| ()), CellAccess::Empty);
    }

    #[test]
    fn the_edge_ring_drags_and_the_inside_types() {
        let mid_y = HEIGHT_DIP / 2.0;
        let mid_x = WIDTH_DIP / 2.0;
        // The ring: both round ends, top and bottom.
        assert!(edge_at(EDGE_DIP - 1.0, mid_y));
        assert!(edge_at(WIDTH_DIP - EDGE_DIP + 1.0, mid_y));
        assert!(edge_at(mid_x, EDGE_DIP - 1.0));
        assert!(edge_at(mid_x, HEIGHT_DIP - EDGE_DIP + 1.0));
        // The inside, the ring's inner boundary included.
        assert!(!edge_at(mid_x, mid_y));
        assert!(!edge_at(EDGE_DIP, mid_y));
        assert!(!edge_at(WIDTH_DIP - EDGE_DIP - 1.0, mid_y));
        assert!(!edge_at(mid_x, EDGE_DIP));
        assert!(!edge_at(mid_x, HEIGHT_DIP - EDGE_DIP - 1.0));
        // Outside the capsule band (the results below it) is not the ring.
        assert!(!edge_at(mid_x, HEIGHT_DIP + 10.0));
        assert!(!edge_at(-1.0, mid_y));
        assert!(!edge_at(WIDTH_DIP + 1.0, mid_y));
    }

    #[test]
    fn nearest_units_follows_the_pointer() {
        let format = TextFormat::with_locale(font_text(), 14.0, FontWeight::NORMAL, "zh-CN")
            .expect("a text format");
        assert_eq!(nearest_units("微信a", &format, -10.0), 0);
        assert_eq!(nearest_units("微信a", &format, 10_000.0), 3);
        assert_eq!(nearest_units("", &format, 10.0), 0);
    }

    #[test]
    fn utf16_offsets_cut_on_characters() {
        assert_eq!(utf16_prefix("微信a", 2), "微信");
        assert_eq!(utf16_prefix("微信a", 0), "");
        assert_eq!(utf16_suffix("微信a", 2), "a");
        assert_eq!(utf16_suffix("微信a", 3), "");
    }

    #[test]
    fn name_runs_highlight_the_matched_characters() {
        let runs = name_runs("微信.lnk", &[0..2, 0..0], 6);
        assert_eq!(
            runs,
            vec![("微信".to_string(), true), (".lnk".to_string(), false)]
        );
        // A fitted name's ellipsis stays plain.
        let runs = name_runs("微信…", &[0..5, 0..0], 3);
        assert_eq!(
            runs,
            vec![("微信".to_string(), true), ("…".to_string(), false)]
        );
    }

    #[test]
    fn fit_path_drops_middle_folders() {
        let format = TextFormat::with_locale(font_text(), 11.5, FontWeight::NORMAL, "zh-CN")
            .expect("a text format");
        let path = r"C:\Users\someone\Desktop\项目\子文件夹\报告";
        let fitted = fit_path(path, 120.0, &format);
        assert!(fitted.starts_with(r"C:\…\"), "{fitted}");
        assert!(fitted.ends_with("报告"), "{fitted}");
        assert_eq!(fit_path(r"C:\Desktop", 400.0, &format), r"C:\Desktop");
    }
}
