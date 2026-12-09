//! File-list item hover details card in its own never-activated, click-through popup window.
//! Shown above Windows preview handler windows (`rf_win::preview_host`). A short leave-grace timer keeps the card across
//! the gap between two rows or tiles; the next item hides it at once and waits its own dwell (issue 293).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::*;
use rf_core::Entry;
use rf_win::dock::island;
use rf_win::dock::layout::Rect;
use rf_win::dock::panel as geo;
use rf_win::git::FileState;

use crate::popup_host::{self, Made, PopupMachine, PopupSpec, PopupStep};
use crate::theme::{self, Palette};

/// How long the pointer must rest on an item before the card opens: the same second the toolkit tooltip waits (upstream 1bc04a08),
/// so a short stop while moving through a folder shows nothing.
pub const DWELL_MS: u64 = crate::folder_view::ITEM_TIP_DELAY.as_millis() as u64;
/// How long an open card stays up after leaving an item so crossing a row/tile gap onto the same item does not flicker.
pub const LEAVE_GRACE_MS: u64 = 120;
const LOOK_EVERY: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TipInput<K> {
    Item(Option<K>),
    /// The pointer left this item. Ignored when it is already on another one: the toolkit may report the new item's enter
    /// before the old item's leave, and that leave must not cancel the new item's wait.
    Leave(K),
    Press,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TipOutput<K> {
    Nothing,
    Show(K),
    Hide,
}

#[derive(Clone, Debug)]
pub struct HoverTipMachine<K> {
    shown: Option<K>,
    dwell: Option<(K, u64)>,
    leave_due: Option<u64>,
    on_item: Option<K>,
    suppressed: Option<K>,
}

impl<K> Default for HoverTipMachine<K> {
    fn default() -> Self {
        Self { shown: None, dwell: None, leave_due: None, on_item: None, suppressed: None }
    }
}

impl<K: Clone + PartialEq> HoverTipMachine<K> {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn shown(&self) -> Option<&K> {
        self.shown.as_ref()
    }

    fn hide(&mut self) -> TipOutput<K> {
        self.dwell = None;
        self.leave_due = None;
        if self.shown.take().is_some() { TipOutput::Hide } else { TipOutput::Nothing }
    }

    pub fn dismiss(&mut self) -> TipOutput<K> {
        self.on_item = None;
        self.hide()
    }

    pub fn input(&mut self, now_ms: u64, input: TipInput<K>) -> TipOutput<K> {
        match input {
            TipInput::Press => {
                self.suppressed = self.on_item.clone();
                self.hide()
            }
            TipInput::Leave(k) => {
                if self.on_item.as_ref() == Some(&k) { self.input(now_ms, TipInput::Item(None)) } else { TipOutput::Nothing }
            }
            TipInput::Item(k) => {
                self.on_item = k.clone();
                if self.suppressed.is_some() && self.suppressed != k {
                    self.suppressed = None;
                }
                match (self.shown.clone(), k) {
                    (Some(cur), Some(next)) => {
                        self.leave_due = None;
                        self.dwell = None;
                        if cur == next {
                            TipOutput::Nothing
                        } else {
                            // Another item: the card goes at once and waits its own dwell for this one (a card for an item the
                            // pointer only passed over stayed a second, Ruchir's test 2026-12-05).
                            self.shown = None;
                            if self.suppressed.as_ref() != Some(&next) {
                                self.dwell = Some((next, now_ms.saturating_add(DWELL_MS)));
                            }
                            TipOutput::Hide
                        }
                    }
                    (Some(_), None) => {
                        self.dwell = None;
                        if self.leave_due.is_none() {
                            self.leave_due = Some(now_ms.saturating_add(LEAVE_GRACE_MS));
                        }
                        TipOutput::Nothing
                    }
                    (None, Some(next)) => {
                        self.leave_due = None;
                        if self.suppressed.as_ref() == Some(&next) {
                            self.dwell = None;
                            TipOutput::Nothing
                        } else {
                            self.dwell = Some((next, now_ms.saturating_add(DWELL_MS)));
                            TipOutput::Nothing
                        }
                    }
                    (None, None) => {
                        self.dwell = None;
                        self.leave_due = None;
                        TipOutput::Nothing
                    }
                }
            }
        }
    }

    pub fn tick(&mut self, now_ms: u64) -> TipOutput<K> {
        if let Some(due) = self.leave_due
            && now_ms >= due
        {
            self.leave_due = None;
            if self.on_item.is_none() {
                return self.hide();
            }
        }
        if let Some((ref k, due)) = self.dwell
            && now_ms >= due
        {
            let k = k.clone();
            self.dwell = None;
            if self.on_item.as_ref() == Some(&k) && self.suppressed.as_ref() != Some(&k) {
                self.shown = Some(k.clone());
                return TipOutput::Show(k);
            }
        }
        TipOutput::Nothing
    }

    pub fn deadline(&self) -> Option<u64> {
        match (self.leave_due, self.dwell.as_ref().map(|(_, d)| *d)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

impl<K: Clone + PartialEq + 'static> PopupMachine for HoverTipMachine<K> {
    type Key = K;
    type Input = TipInput<K>;

    fn shown(&self) -> Option<&K> {
        self.shown()
    }
    fn input(&mut self, now_ms: u64, input: Self::Input) -> PopupStep<K> {
        map_step(self.input(now_ms, input))
    }
    fn tick(&mut self, now_ms: u64) -> PopupStep<K> {
        map_step(self.tick(now_ms))
    }
    fn dismiss(&mut self) -> PopupStep<K> {
        map_step(self.dismiss())
    }
    fn deadline(&self) -> Option<u64> {
        self.deadline()
    }
}

fn map_step<K>(out: TipOutput<K>) -> PopupStep<K> {
    match out {
        TipOutput::Nothing => PopupStep::Nothing,
        TipOutput::Show(k) => PopupStep::Show(k),
        TipOutput::Hide => PopupStep::Hide,
    }
}

/// Logical size `(width, height)` for `item_tip_card` plus card padding and border.
/// Accounts for wrapped value lines (e.g. long Size or Path rows) so the bottom rows are never clipped (#1528).
pub fn estimate_card_size(title: &str, rows: &[(&'static str, String)], has_git: bool) -> (f32, f32) {
    let longest_row = rows.iter().map(|(l, v)| l.chars().count() + v.chars().count() + 4).max().unwrap_or(0);
    let chars = title.chars().count().max(longest_row);
    let w = (chars as f32 * 7.2 + 44.0).clamp(220.0, 360.0);
    let title_lines = ((title.chars().count() as f32 * 7.8) / (w - 36.0)).ceil().clamp(1.0, 3.0);
    let value_w = (w - 130.0).max(90.0);
    let rows_h: f32 = rows
        .iter()
        .map(|(_, v)| {
            let lines = ((v.chars().count() as f32 * 6.8) / value_w).ceil().clamp(1.0, 4.0);
            lines * 16.0 + 4.0
        })
        .sum::<f32>()
        + if has_git { 20.0 } else { 0.0 };
    let h = 24.0 + title_lines * 20.0 + if rows_h > 0.0 { 17.0 + rows_h } else { 0.0 };
    (w, h.max(44.0))
}

/// Screen rectangle (device px) near `cursor`, flipped left/up if needed and clamped to `work`.
pub fn place_tip(cursor: (i32, i32), size_logical: (f32, f32), scale: f32, work: Rect) -> Rect {
    let s = scale.max(0.5);
    let w = (size_logical.0 * s).round() as i32;
    let h = (size_logical.1 * s).round() as i32;
    let ox = (14.0 * s).round() as i32;
    let oy = (18.0 * s).round() as i32;
    let mut left = cursor.0 + ox;
    if left + w > work.right {
        left = cursor.0 - w - ox;
    }
    let mut top = cursor.1 + oy;
    if top + h > work.bottom {
        top = cursor.1 - h - (8.0 * s).round() as i32;
    }
    let max_left = (work.right - w).max(work.left);
    let max_top = (work.bottom - h).max(work.top);
    left = left.clamp(work.left, max_left);
    top = top.clamp(work.top, max_top);
    Rect { left, top, right: left + w, bottom: top + h }
}

pub type ItemTipKey = (isize, String);

#[derive(Clone)]
pub struct ItemTipData {
    pub entry: Entry,
    pub path: Option<PathBuf>,
    pub folder_size: Option<String>,
    pub media: Vec<(&'static str, String)>,
    pub git: Option<FileState>,
    pub dark: bool,
    pub owner_hwnd: isize,
    pub scale: f32,
    pub work: Rect,
    pub display: Option<DisplayId>,
}

#[derive(Default)]
struct HoverTipSpec {
    anchor: Option<(ItemTipKey, ItemTipData)>,
    shown_data: Option<ItemTipData>,
}

impl PopupSpec for HoverTipSpec {
    type Machine = HoverTipMachine<ItemTipKey>;
    type View = HoverTipView;

    fn show_now(key: ItemTipKey, _started: Instant, cx: &mut App) {
        show_now(key, false, cx);
    }

    fn on_hide_begin(state: &mut Self) {
        state.shown_data = None;
    }

    fn on_hidden(view: &mut Self::View, _window: &mut Window, cx: &mut Context<Self::View>) {
        view.on_hidden(cx);
    }
}

pub fn hover(anchor: Option<(ItemTipKey, ItemTipData)>, cx: &mut App) {
    let input = match anchor {
        Some((key, data)) => {
            popup_host::host_mut::<HoverTipSpec>(cx).state.anchor = Some((key.clone(), data));
            TipInput::Item(Some(key))
        }
        None => TipInput::Item(None),
    };
    popup_host::feed::<HoverTipSpec>(input, cx);
}

/// The pointer left the item with this key (see `TipInput::Leave`).
pub fn hover_leave(key: ItemTipKey, cx: &mut App) {
    if popup_host::has_host::<HoverTipSpec>(cx) {
        popup_host::feed::<HoverTipSpec>(TipInput::Leave(key), cx);
    }
}

pub fn update_media(path: &PathBuf, media: Vec<(&'static str, String)>, cx: &mut App) {
    if !popup_host::has_host::<HoverTipSpec>(cx) {
        return;
    }
    if let Some((_, ref mut d)) = popup_host::host_mut::<HoverTipSpec>(cx).state.anchor
        && d.path.as_ref() == Some(path)
    {
        d.media = media.clone();
    }
    let Some(h) = popup_host::try_host::<HoverTipSpec>(cx) else { return };
    if !h.shown {
        return;
    }
    let Some(mut data) = h.state.shown_data.clone().filter(|d| d.path.as_ref() == Some(path)) else {
        return;
    };
    data.media = media;
    let Some(key) = h.machine.shown().cloned() else { return };
    popup_host::host_mut::<HoverTipSpec>(cx).state.shown_data = Some(data);
    cx.defer(move |cx| show_now(key, true, cx));
}

pub fn press(cx: &mut App) {
    if popup_host::has_host::<HoverTipSpec>(cx) {
        popup_host::feed::<HoverTipSpec>(TipInput::Press, cx);
    }
}

pub fn dismiss(cx: &mut App) {
    popup_host::dismiss::<HoverTipSpec>(cx);
}

pub fn shutdown(cx: &mut App) {
    popup_host::shutdown::<HoverTipSpec>(cx);
}

fn ensure_window(data: &ItemTipData, cx: &mut App) -> Option<(WindowHandle<HoverTipView>, isize)> {
    if let Some(m) = popup_host::try_host::<HoverTipSpec>(cx).and_then(|h| h.made)
        && m.handle.update(cx, |_, _, _| ()).is_ok()
    {
        return Some((m.handle, m.hwnd));
    }
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(point(px(0.), px(0.)), size(px(260.), px(120.))))),
        display_id: data.display,
        titlebar: None,
        focus: false,
        show: false,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..Default::default()
    };
    let handle = cx.open_window(opts, move |_, cx| cx.new(|_| HoverTipView::new())).ok()?;
    let hwnd = handle
        .update(cx, |_, window, _| crate::look::window::hwnd_of(window))
        .ok()
        .filter(|h| *h != 0)?;
    if let Err(e) = island::make_popup(hwnd) {
        log::warn!("hover_tip: could not style popup window: {e:#}");
    }
    rf_win::window::set_click_through(hwnd);
    popup_host::host_mut::<HoverTipSpec>(cx).made = Some(Made { handle, hwnd });
    Some((handle, hwnd))
}

fn show_now(key: ItemTipKey, is_swap: bool, cx: &mut App) {
    let Some(h) = popup_host::try_host::<HoverTipSpec>(cx) else { return };
    if h.machine.shown() != Some(&key) {
        return;
    }
    if crate::fluent_menu::is_open(cx) {
        dismiss(cx);
        return;
    }
    let Some(data) = h
        .state
        .anchor
        .as_ref()
        .filter(|(k, _)| k == &key)
        .map(|(_, d)| d.clone())
        .or_else(|| is_swap.then(|| h.state.shown_data.clone()).flatten())
    else {
        return;
    };
    let was_shown = h.shown;
    if data.owner_hwnd == 0 || rf_win::dock::foreground_root() != data.owner_hwnd {
        dismiss(cx);
        return;
    }
    let Some((handle, hwnd)) = ensure_window(&data, cx) else { return };
    let Some(cursor) = geo::cursor() else {
        dismiss(cx);
        return;
    };
    let rows = match data.path.as_ref() {
        Some(p) => crate::preview::item_property_rows(p, &data.entry, data.folder_size.clone(), &data.media),
        None => Vec::new(),
    };
    let size_logical = estimate_card_size(data.entry.shown(), &rows, data.git.is_some());
    let rect = place_tip(cursor, size_logical, data.scale, data.work);
    let shown_copy = data.clone();
    let generation = popup_host::mark_shown::<HoverTipSpec>(cx, |s| s.shown_data = Some(shown_copy));
    let owner_hwnd = data.owner_hwnd;
    let dark = data.dark;
    let _ = handle.update(cx, |v, _, cx| v.set_data(data, cx));
    cx.spawn(async move |cx| {
        if !was_shown {
            let _ = handle.update(cx, |_, window, _| window.refresh());
            cx.background_executor().timer(Duration::from_millis(17)).await;
        }
        if cx.update(|cx| {
            popup_host::try_host::<HoverTipSpec>(cx).is_none_or(|h| h.generation != generation)
                || crate::fluent_menu::is_open(cx)
                || rf_win::dock::foreground_root() != owner_hwnd
        }) {
            return;
        }
        rf_win::window::set_dark_mode(hwnd, dark);
        geo::show_at(hwnd, rect);
        cx.update(|cx| {
            popup_host::start_looking::<HoverTipSpec>(generation, LOOK_EVERY, move |g, cx| look_once(g, owner_hwnd, cx), cx);
        });
    })
    .detach();
}

fn look_once(generation: u64, owner_hwnd: isize, cx: &mut App) -> bool {
    let Some(h) = popup_host::try_host::<HoverTipSpec>(cx) else { return false };
    if !h.shown || h.generation != generation {
        return false;
    }
    if crate::fluent_menu::is_open(cx) || rf_win::dock::foreground_root() != owner_hwnd {
        dismiss(cx);
        return false;
    }
    if let (Some(c), Some([l, t, r, b])) = (geo::cursor(), rf_win::window::rect_of(owner_hwnd)) {
        if c.0 < l || c.0 >= r || c.1 < t || c.1 >= b {
            dismiss(cx);
            return false;
        }
    }
    true
}

pub struct HoverTipView {
    data: Option<ItemTipData>,
}

impl HoverTipView {
    fn new() -> Self {
        Self { data: None }
    }

    fn set_data(&mut self, data: ItemTipData, cx: &mut Context<Self>) {
        self.data = Some(data);
        cx.notify();
    }

    fn on_hidden(&mut self, cx: &mut Context<Self>) {
        self.data = None;
        cx.notify();
    }
}

impl Render for HoverTipView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let Some(d) = &self.data else {
            return div().size_full().into_any_element();
        };
        let p = Palette::for_window(window);
        let card = crate::folder_view::item_tip_card(&d.entry, d.path.as_ref(), d.folder_size.clone(), &d.media, d.git, &p);
        div()
            .size_full()
            .rounded(theme::RADIUS)
            .bg(p.card_bg)
            .border_1()
            .border_color(p.border)
            .px(px(10.))
            .py(px(8.))
            .child(card)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{DWELL_MS as D, HoverTipMachine, Rect, TipInput, TipOutput, place_tip};

    #[test]
    fn dwell_opens_after_the_dwell_and_not_before() {
        let mut m = HoverTipMachine::new();
        assert_eq!(m.input(0, TipInput::Item(Some(1))), TipOutput::Nothing);
        assert_eq!(m.tick(D - 1), TipOutput::Nothing);
        assert_eq!(m.tick(D), TipOutput::Show(1));
        assert_eq!(m.shown(), Some(&1));
    }

    #[test]
    fn moving_to_another_item_hides_at_once_and_waits_the_dwell_again() {
        let mut m = HoverTipMachine::new();
        m.input(0, TipInput::Item(Some(1)));
        assert_eq!(m.tick(D), TipOutput::Show(1));
        assert_eq!(m.input(D + 20, TipInput::Item(Some(2))), TipOutput::Hide);
        assert_eq!(m.shown(), None);
        assert_eq!(m.tick(D + 20 + D - 1), TipOutput::Nothing);
        assert_eq!(m.tick(D + 20 + D), TipOutput::Show(2));
        assert_eq!(m.shown(), Some(&2));
    }

    #[test]
    fn brief_gap_keeps_the_card_but_the_next_item_hides_it_and_a_long_gap_hides() {
        let mut m = HoverTipMachine::new();
        m.input(0, TipInput::Item(Some(1)));
        assert_eq!(m.tick(D), TipOutput::Show(1));
        assert_eq!(m.input(D + 50, TipInput::Item(None)), TipOutput::Nothing);
        assert_eq!(m.tick(D + 120), TipOutput::Nothing);
        assert_eq!(m.input(D + 130, TipInput::Item(Some(2))), TipOutput::Hide);
        assert_eq!(m.input(D + 200, TipInput::Item(None)), TipOutput::Nothing);
        assert_eq!(m.tick(D + 320), TipOutput::Nothing);

        let mut m = HoverTipMachine::new();
        m.input(0, TipInput::Item(Some(1)));
        assert_eq!(m.tick(D), TipOutput::Show(1));
        assert_eq!(m.input(D + 50, TipInput::Item(None)), TipOutput::Nothing);
        assert_eq!(m.tick(D + 170), TipOutput::Hide);
    }

    #[test]
    fn a_late_leave_of_the_old_item_does_not_cancel_the_new_items_wait() {
        let mut m = HoverTipMachine::new();
        m.input(0, TipInput::Item(Some(1)));
        assert_eq!(m.tick(D), TipOutput::Show(1));
        // moving up: item 2 reports its enter before item 1 reports its leave
        assert_eq!(m.input(D + 20, TipInput::Item(Some(2))), TipOutput::Hide);
        assert_eq!(m.input(D + 20, TipInput::Leave(1)), TipOutput::Nothing);
        assert_eq!(m.tick(2 * D + 20), TipOutput::Show(2));
        // the real leave of item 2 still counts
        assert_eq!(m.input(2 * D + 30, TipInput::Leave(2)), TipOutput::Nothing);
        assert_eq!(m.tick(2 * D + 150), TipOutput::Hide);
    }

    #[test]
    fn press_hides_and_suppresses_until_leave() {
        let mut m = HoverTipMachine::new();
        m.input(0, TipInput::Item(Some(1)));
        assert_eq!(m.tick(D), TipOutput::Show(1));
        assert_eq!(m.input(D + 10, TipInput::Press), TipOutput::Hide);
        m.input(D + 20, TipInput::Item(Some(1)));
        assert_eq!(m.tick(D + 500), TipOutput::Nothing);
        m.input(D + 510, TipInput::Item(Some(2)));
        assert_eq!(m.tick(2 * D + 510), TipOutput::Show(2));
    }

    #[test]
    fn place_tip_flips_and_clamps_within_monitor_work_area() {
        let work = Rect { left: 1920, top: 0, right: 3840, bottom: 1040 };
        let r = place_tip((3800, 1020), (300.0, 140.0), 1.0, work);
        assert!(r.right <= work.right && r.left >= work.left);
        assert!(r.bottom <= work.bottom && r.top >= work.top);
    }

    #[test]
    fn estimate_card_size_grows_for_wrapped_rows() {
        let short = vec![("Boyut", "12 KB".into()), ("Konum", r"C:\a".into())];
        let wrapped = vec![
            ("Boyut", "12.4 GB (13,314,398,617 bytes)".into()),
            ("Konum", r"C:\Users\example\Documents\VeryLongFolderName\SubFolder\Nested".into()),
        ];
        let (_, h_short) = super::estimate_card_size("file.bin", &short, false);
        let (_, h_wrapped) = super::estimate_card_size("file.bin", &wrapped, false);
        assert!(h_wrapped >= h_short + 16.0, "wrapped rows must increase tooltip height ({h_wrapped} vs {h_short})");
    }
}
