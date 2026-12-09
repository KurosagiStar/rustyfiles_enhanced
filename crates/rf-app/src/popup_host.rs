//! Shared singleton state-machine host for never-activated hover/tooltip popup windows
//! (`hover_tip`, `dock::hover_preview`, and `dock::tray_tip`).

use std::time::{Duration, Instant};

use gpui_kit::*;
use rf_win::dock::panel as geo;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PopupStep<K> {
    Nothing,
    Show(K),
    Hide,
}

pub trait PopupMachine {
    type Key: Clone + PartialEq + 'static;
    type Input: 'static;

    fn shown(&self) -> Option<&Self::Key>;
    fn input(&mut self, now_ms: u64, input: Self::Input) -> PopupStep<Self::Key>;
    fn tick(&mut self, now_ms: u64) -> PopupStep<Self::Key>;
    fn dismiss(&mut self) -> PopupStep<Self::Key>;
    fn deadline(&self) -> Option<u64>;
}

pub struct Made<V> {
    pub handle: WindowHandle<V>,
    pub hwnd: isize,
}

impl<V> Clone for Made<V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V> Copy for Made<V> {}

pub trait PopupSpec: Default + Sized + 'static {
    type Machine: PopupMachine + Default;
    type View: Render;

    fn show_now(key: <Self::Machine as PopupMachine>::Key, started: Instant, cx: &mut App);
    fn on_hide_begin(_state: &mut Self) {}
    fn on_hidden(view: &mut Self::View, window: &mut Window, cx: &mut Context<Self::View>);
}

pub struct PopupHost<S: PopupSpec> {
    pub machine: S::Machine,
    pub state: S,
    pub made: Option<Made<S::View>>,
    pub t0: Instant,
    pub timer: Option<Task<()>>,
    pub looker: Option<Task<()>>,
    pub shown: bool,
    pub generation: u64,
}

impl<S: PopupSpec> Global for PopupHost<S> {}

pub fn has_host<S: PopupSpec>(cx: &App) -> bool {
    cx.has_global::<PopupHost<S>>()
}

pub fn try_host<S: PopupSpec>(cx: &App) -> Option<&PopupHost<S>> {
    cx.try_global::<PopupHost<S>>()
}

pub fn host_mut<S: PopupSpec>(cx: &mut App) -> &mut PopupHost<S> {
    if !cx.has_global::<PopupHost<S>>() {
        cx.set_global(PopupHost::<S> {
            machine: S::Machine::default(),
            state: S::default(),
            made: None,
            t0: Instant::now(),
            timer: None,
            looker: None,
            shown: false,
            generation: 0,
        });
    }
    cx.global_mut::<PopupHost<S>>()
}

pub fn is_shown<S: PopupSpec>(cx: &App) -> bool {
    try_host::<S>(cx).is_some_and(|h| h.shown)
}

pub fn window_ids<S: PopupSpec>(cx: &App) -> Vec<WindowId> {
    try_host::<S>(cx).and_then(|h| h.made.as_ref().map(|m| m.handle.window_id())).into_iter().collect()
}

pub fn mark_shown<S: PopupSpec>(cx: &mut App, update: impl FnOnce(&mut S)) -> u64 {
    let host = host_mut::<S>(cx);
    host.generation += 1;
    host.shown = true;
    update(&mut host.state);
    host.generation
}

pub fn feed<S: PopupSpec>(input: <S::Machine as PopupMachine>::Input, cx: &mut App) {
    let host = host_mut::<S>(cx);
    let now = host.t0.elapsed().as_millis() as u64;
    let out = host.machine.input(now, input);
    act::<S>(out, cx);
    rearm::<S>(cx);
}

pub fn dismiss<S: PopupSpec>(cx: &mut App) {
    if !has_host::<S>(cx) {
        return;
    }
    let out = cx.global_mut::<PopupHost<S>>().machine.dismiss();
    act::<S>(out, cx);
    rearm::<S>(cx);
}

pub fn shutdown<S: PopupSpec>(cx: &mut App) {
    if !has_host::<S>(cx) {
        return;
    }
    let host = cx.remove_global::<PopupHost<S>>();
    if let Some(m) = host.made {
        let _ = m.handle.update(cx, |v, window, cx| {
            S::on_hidden(v, window, cx);
            window.remove_window();
        });
    }
}

pub fn start_looking<S: PopupSpec>(
    generation: u64,
    interval: Duration,
    mut check: impl FnMut(u64, &mut App) -> bool + 'static,
    cx: &mut App,
) {
    let task = cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(interval).await;
            if !cx.update(|cx| check(generation, cx)) {
                break;
            }
        }
    });
    let host = host_mut::<S>(cx);
    if host.generation == generation {
        host.looker = Some(task);
    }
}

fn act<S: PopupSpec>(out: PopupStep<<S::Machine as PopupMachine>::Key>, cx: &mut App) {
    match out {
        PopupStep::Show(key) => {
            let started = Instant::now();
            cx.spawn(async move |cx| {
                cx.update(|cx| S::show_now(key, started, cx));
            })
            .detach();
        }
        PopupStep::Hide => {
            cx.spawn(async move |cx| {
                let Some((handle, hwnd)) = cx.update(hide_begin::<S>) else { return };
                geo::hide(hwnd);
                cx.update(|cx| {
                    let _ = handle.update(cx, |v, window, cx| S::on_hidden(v, window, cx));
                });
            })
            .detach();
        }
        PopupStep::Nothing => {}
    }
}

fn rearm<S: PopupSpec>(cx: &mut App) {
    let (due, now) = {
        let host = host_mut::<S>(cx);
        (host.machine.deadline(), host.t0.elapsed().as_millis() as u64)
    };
    let timer = due.map(|due| {
        let wait = due.saturating_sub(now);
        cx.spawn(async move |cx| {
            cx.background_executor().timer(Duration::from_millis(wait)).await;
            cx.update(tick::<S>);
        })
    });
    host_mut::<S>(cx).timer = timer;
}

fn tick<S: PopupSpec>(cx: &mut App) {
    let Some(host) = try_host::<S>(cx) else { return };
    let now = host.t0.elapsed().as_millis() as u64;
    let out = cx.global_mut::<PopupHost<S>>().machine.tick(now);
    act::<S>(out, cx);
    rearm::<S>(cx);
}

fn hide_begin<S: PopupSpec>(cx: &mut App) -> Option<(WindowHandle<S::View>, isize)> {
    let h = try_host::<S>(cx)?;
    if h.machine.shown().is_some() || !h.shown {
        return None;
    }
    let made = h.made.as_ref()?;
    let (handle, hwnd) = (made.handle, made.hwnd);
    let h = cx.global_mut::<PopupHost<S>>();
    h.shown = false;
    S::on_hide_begin(&mut h.state);
    h.generation += 1;
    h.looker = None;
    Some((handle, hwnd))
}
