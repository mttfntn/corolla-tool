//! Owns the one overlay window: where it is, what it shows and which circle the
//! cursor is on. Lock order rule: never call a window method while holding
//! `phase`, because window calls from the gesture thread wait on the main
//! thread, which may itself be waiting for `phase` in a drag event.

use crate::gesture::{Sample, Signal};
use crate::settings::Store;
use crate::tools::{self, Item};
use crate::{engines, engines::inspect, formats, queue::Progress, queue::Queue};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(target_os = "macos")]
use tauri::LogicalPosition;
#[cfg(not(target_os = "macos"))]
use tauri::PhysicalPosition;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

/// Logical pixels. The window is 640 wide, so nothing may reach past 320.
const BASE_ORBIT: f64 = 165.0;
const BASE_CIRCLE: f64 = 56.0;
const LIMIT: f64 = 296.0;
/// Space kept between neighbouring circles.
const GAP: f64 = 10.0;
/// A drop this near a circle still counts: wrists aren't exact.
const HIT_MARGIN: f64 = 10.0;
/// Tauri types a drag's position as physical pixels, but on macOS the numbers it
/// passes on are points (wry's AppKit code), which differ on a Retina screen.
const DRAG_IN_POINTS: bool = cfg!(target_os = "macos");
/// The disc shown while converting. Esc stops the work when the cursor is on it,
/// so an Esc meant for another app can't throw away a long conversion.
const BUSY_DISC: f64 = 132.0;
/// The button in its middle, with some room around it.
const HUB_HIT: f64 = 34.0;
/// Width and height of the properties panel once it's been dropped on.
const PANEL: (f64, f64) = (400.0, 280.0);
/// How long after button-up a drop may still arrive before giving up.
const DROP_GRACE: Duration = Duration::from_millis(400);

/// Where circles sit: evenly around one ring, the first at the top, clockwise.
#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
pub struct Ring {
    pub count: usize,
    pub orbit: f64,
    pub circle: f64,
    /// Radius of the dark disc behind everything.
    pub disc: f64,
}

/// The ring widens to fit more circles, and they only shrink once it's full.
pub fn ring(count: usize) -> Ring {
    let half_step = (std::f64::consts::PI / count.max(1) as f64).sin();
    let needed = if count > 2 { (BASE_CIRCLE + GAP / 2.0) / half_step } else { BASE_ORBIT };
    let wanted = needed.max(BASE_ORBIT);
    let (orbit, circle) = if wanted + BASE_CIRCLE <= LIMIT {
        (wanted, BASE_CIRCLE)
    } else {
        let circle = (LIMIT * half_step - GAP / 2.0) / (1.0 + half_step);
        (LIMIT - circle, circle)
    };
    Ring { count, orbit, circle, disc: orbit + circle + 16.0 }
}

impl Ring {
    /// Offset of a circle's centre from the wheel's. Angle 0 is up, growing clockwise.
    pub fn centre(&self, index: usize) -> (f64, f64) {
        let angle = index as f64 * std::f64::consts::TAU / self.count.max(1) as f64;
        (self.orbit * angle.sin(), -self.orbit * angle.cos())
    }

    /// Which circle is at an offset from the wheel's centre, in logical pixels.
    pub fn hit(&self, dx: f64, dy: f64) -> Option<usize> {
        (0..self.count).find(|&i| {
            let (x, y) = self.centre(i);
            (dx - x).hypot(dy - y) <= self.circle + HIT_MARGIN
        })
    }
}

enum Phase {
    Hidden,
    /// Invisible window under the cursor, waiting to learn if files are dragged.
    Catching,
    /// `video` is the clip INFO would describe.
    Open { items: Vec<Item>, ring: Ring, hover: Option<usize>, video: Option<PathBuf> },
    /// The properties panel stays until it's clicked or Esc is pressed.
    Info,
}

#[derive(Serialize, Clone)]
struct PlacedItem {
    #[serde(flatten)]
    item: Item,
    x: f64,
    y: f64,
}

#[derive(Serialize, Clone)]
struct OpenPayload {
    items: Vec<PlacedItem>,
    circle: f64,
    disc: f64,
    count: usize,
    total_bytes: u64,
}

#[derive(Serialize, Clone)]
struct ProgressPayload {
    #[serde(flatten)]
    progress: Progress,
    disc: f64,
}

#[derive(Serialize, Clone)]
struct InfoPayload {
    title: String,
    rows: Vec<(&'static str, String)>,
}

pub struct Controller {
    app: AppHandle,
    phase: Mutex<Phase>,
    /// Bumped whenever the wheel opens or closes, so stale timers do nothing.
    generation: AtomicU64,
    /// Bumped when the properties being read are no longer wanted.
    info: AtomicU64,
    info_started: AtomicBool,
    /// The window is showing progress.
    busy: AtomicBool,
    /// While busy, the cursor is on the disc.
    near: AtomicBool,
    /// The window takes clicks instead of letting them through.
    clickable: AtomicBool,
    escape_held: AtomicBool,
    pub enabled: AtomicBool,
}

impl Controller {
    /// Starts hidden and switched on; main.rs then applies the saved on/off.
    pub fn new(app: AppHandle) -> Arc<Self> {
        Arc::new(Self {
            app,
            phase: Mutex::new(Phase::Hidden),
            generation: AtomicU64::new(0),
            info: AtomicU64::new(0),
            info_started: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            near: AtomicBool::new(false),
            clickable: AtomicBool::new(true),
            escape_held: AtomicBool::new(true),
            enabled: AtomicBool::new(true),
        })
    }

    fn window(&self) -> Option<WebviewWindow> {
        self.app.get_webview_window("wheel")
    }

    /// Handles the gesture thread's signals: Arm shows the invisible catcher
    /// under the cursor (only when switched on), Follow moves it, Expired and
    /// Release hide it again unless files arrived.
    pub fn on_signal(self: &Arc<Self>, signal: Signal) {
        match signal {
            Signal::Arm { x, y } => {
                if !self.enabled.load(Ordering::Relaxed) {
                    return;
                }
                self.generation.fetch_add(1, Ordering::SeqCst);
                self.forget_info();
                self.busy.store(false, Ordering::SeqCst);
                *self.phase.lock().unwrap() = Phase::Catching;
                let _ = self.app.emit("wheel:catch", ());
                if let Some(w) = self.window() {
                    self.set_clickable(&w, true);
                    place_centered(&w, x, y);
                    let _ = w.show();
                }
            }
            Signal::Follow { x, y } => {
                let catching = matches!(*self.phase.lock().unwrap(), Phase::Catching);
                if catching {
                    if let Some(w) = self.window() {
                        place_centered(&w, x, y);
                    }
                }
            }
            Signal::Expired => {
                let catching = matches!(*self.phase.lock().unwrap(), Phase::Catching);
                if catching {
                    self.settle();
                }
            }
            Signal::Release => {
                let (catching, open) = {
                    let phase = self.phase.lock().unwrap();
                    (matches!(*phase, Phase::Catching), matches!(*phase, Phase::Open { .. }))
                };
                if catching {
                    self.settle();
                } else if open {
                    // The drop event may still be on its way; close only if it never comes.
                    let this = self.clone();
                    let generation = self.generation.load(Ordering::SeqCst);
                    std::thread::spawn(move || {
                        std::thread::sleep(DROP_GRACE);
                        if this.generation.load(Ordering::SeqCst) == generation {
                            this.settle();
                        }
                    });
                }
            }
        }
    }

    /// Files reached the catcher: work out the circles for them and open the wheel.
    pub fn on_drag_enter(&self, paths: Vec<PathBuf>) {
        {
            let phase = self.phase.lock().unwrap();
            if matches!(*phase, Phase::Hidden | Phase::Info) {
                return;
            }
        }
        let items = items_for(&self.app, &paths);
        let video = paths.first().filter(|_| items.iter().any(|i| i.id == tools::INFO)).cloned();
        self.forget_info();
        let ring = ring(items.len());
        let placed: Vec<PlacedItem> = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let (x, y) = ring.centre(i);
                PlacedItem { item: item.clone(), x, y }
            })
            .collect();
        let total_bytes = paths.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
        let payload =
            OpenPayload { items: placed, circle: ring.circle, disc: ring.disc, count: paths.len(), total_bytes };
        *self.phase.lock().unwrap() = Phase::Open { items, ring, hover: None, video };
        let _ = self.app.emit("wheel:open", payload);
    }

    /// `x` and `y` are relative to the window, in the units of `DRAG_IN_POINTS`.
    pub fn on_drag_over(self: &Arc<Self>, x: f64, y: f64) {
        let Some(over) = self.circle_at(x, y) else { return };
        let changed = {
            let mut phase = self.phase.lock().unwrap();
            match &mut *phase {
                Phase::Open { hover, .. } if *hover != over => {
                    *hover = over;
                    true
                }
                _ => false,
            }
        };
        if changed {
            let _ = self.app.emit("wheel:hover", over);
            if let Some(video) = self.info_at(over) {
                self.read_info(video);
            }
        }
    }

    /// The cursor left the window: clear the highlighted circle.
    pub fn on_drag_leave(&self) {
        let changed = {
            let mut phase = self.phase.lock().unwrap();
            match &mut *phase {
                Phase::Open { hover, .. } if hover.is_some() => {
                    *hover = None;
                    true
                }
                _ => false,
            }
        };
        if changed {
            let _ = self.app.emit("wheel:hover", Option::<usize>::None);
        }
    }

    /// Files dropped: queue them if they landed on a usable circle, then close
    /// the wheel (or switch it to progress).
    pub fn on_drop(self: &Arc<Self>, paths: Vec<PathBuf>, x: f64, y: f64) {
        let over = self.circle_at(x, y).flatten();
        if let Some(video) = self.info_at(over) {
            self.read_info(video);
            // A new generation, so the timer started by the button-up can't close it.
            self.generation.fetch_add(1, Ordering::SeqCst);
            *self.phase.lock().unwrap() = Phase::Info;
            let _ = self.app.emit("wheel:pin", PANEL);
            return;
        }
        let chosen = over.and_then(|i| {
            match &*self.phase.lock().unwrap() {
                Phase::Open { items, .. } => items.get(i).and_then(|item| item.action.clone()),
                _ => None,
            }
        });
        if let Some(action) = chosen {
            self.app.state::<Arc<Queue>>().enqueue(paths, action);
        }
        self.settle();
    }

    /// The clip to describe, if this circle is INFO.
    fn info_at(&self, circle: Option<usize>) -> Option<PathBuf> {
        match &*self.phase.lock().unwrap() {
            Phase::Open { items, video, .. } => {
                items.get(circle?).filter(|item| item.id == tools::INFO).and(video.clone())
            }
            _ => None,
        }
    }

    /// Reads the properties once per open wheel, only when they're asked for, and
    /// sends them to the page: at once, and again when the frames are counted.
    fn read_info(self: &Arc<Self>, path: PathBuf) {
        if self.info_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let token = self.info.load(Ordering::SeqCst);
        let this = self.clone();
        std::thread::spawn(move || {
            let stale = || this.info.load(Ordering::SeqCst) != token;
            let title = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let show = |rows| {
                if !stale() {
                    let _ = this.app.emit("wheel:info", InfoPayload { title: title.clone(), rows });
                }
            };
            let found = this.app.state::<Arc<engines::Tools>>();
            let Some(probe) = inspect::ffprobe(&found) else { return };
            match inspect::read(&probe, &path, &stale) {
                Ok(mut info) => {
                    show(info.rows(true));
                    let _ = inspect::count_frames(&probe, &path, &mut info, &stale);
                    show(info.rows(false));
                }
                Err(error) => show(vec![("ERROR", error)]),
            }
        });
    }

    /// Stops reading properties nobody is looking at any more.
    fn forget_info(&self) {
        self.info.fetch_add(1, Ordering::SeqCst);
        self.info_started.store(false, Ordering::SeqCst);
    }

    /// Outer None: no wheel is open. Inner None: the cursor isn't on a usable circle.
    /// A greyed-out circle counts as nothing, so it can't highlight or be dropped on.
    fn circle_at(&self, x: f64, y: f64) -> Option<Option<usize>> {
        let ring = match &*self.phase.lock().unwrap() {
            Phase::Open { ring, .. } => *ring,
            _ => return None,
        };
        let w = self.window()?;
        let scale = w.scale_factor().ok()?;
        let size = w.outer_size().ok()?;
        let dx = from_centre(x, size.width, scale, DRAG_IN_POINTS);
        let dy = from_centre(y, size.height, scale, DRAG_IN_POINTS);
        let hit = ring.hit(dx, dy);
        let phase = self.phase.lock().unwrap();
        let Phase::Open { items, .. } = &*phase else { return None };
        Some(hit.filter(|&i| items.get(i).is_some_and(|item| !item.disabled)))
    }

    fn set_clickable(&self, w: &WebviewWindow, on: bool) {
        if self.clickable.swap(on, Ordering::SeqCst) != on {
            let _ = w.set_ignore_cursor_events(!on);
        }
    }

    /// Runs on every look at the mouse. The window floats over other apps, so it
    /// takes clicks only while the cursor is on the button or the panel, and lets
    /// everything else through.
    pub fn on_pointer(&self, s: Sample) {
        let escape = s.escape && !self.escape_held.load(Ordering::SeqCst);
        self.escape_held.store(s.escape, Ordering::SeqCst);
        let (hidden, info) = {
            let phase = self.phase.lock().unwrap();
            (matches!(*phase, Phase::Hidden), matches!(*phase, Phase::Info))
        };
        if !hidden && escape {
            return self.settle();
        }
        let busy = hidden && self.busy.load(Ordering::SeqCst);
        if !info && !busy {
            return;
        }
        let Some(w) = self.window() else { return };
        let Some((dx, dy)) = pointer_offset(&w, s.x, s.y) else { return };
        if info {
            self.set_clickable(&w, dx.abs() <= PANEL.0 / 2.0 && dy.abs() <= PANEL.1 / 2.0);
            return;
        }
        let distance = dx.hypot(dy);
        let near = distance <= BUSY_DISC;
        if self.near.swap(near, Ordering::SeqCst) != near {
            let _ = self.app.emit("wheel:near", near);
        }
        self.set_clickable(&w, distance <= HUB_HIT);
        if near && escape {
            self.app.state::<Arc<Queue>>().cancel();
        }
    }

    /// A click that reached the window: on the panel it closes it, on the button
    /// it stops the work.
    fn on_click(&self) {
        let (hidden, info) = {
            let phase = self.phase.lock().unwrap();
            (matches!(*phase, Phase::Hidden), matches!(*phase, Phase::Info))
        };
        if info {
            self.settle();
        } else if hidden && self.busy.load(Ordering::SeqCst) {
            self.app.state::<Arc<Queue>>().cancel();
        }
    }

    /// The gesture is over: show progress if a conversion is running, else hide.
    pub fn settle(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.forget_info();
        self.busy.store(false, Ordering::SeqCst);
        *self.phase.lock().unwrap() = Phase::Hidden;
        self.show_progress_or_hide();
    }

    /// Called by the queue on every change.
    pub fn on_queue_changed(&self) {
        let idle = matches!(*self.phase.lock().unwrap(), Phase::Hidden);
        if idle {
            self.show_progress_or_hide();
        }
    }

    fn show_progress_or_hide(&self) {
        let Some(w) = self.window() else { return };
        match self.app.state::<Arc<Queue>>().snapshot() {
            Some(progress) => {
                let _ = self.app.emit("wheel:progress", ProgressPayload { progress, disc: BUSY_DISC });
                if !self.busy.swap(true, Ordering::SeqCst) {
                    // Clicks go through, until on_pointer finds the cursor on the button.
                    self.near.store(false, Ordering::SeqCst);
                    let _ = self.app.emit("wheel:near", false);
                    self.set_clickable(&w, false);
                    let _ = w.show();
                }
            }
            None => {
                self.busy.store(false, Ordering::SeqCst);
                let _ = self.app.emit("wheel:hide", ());
                let _ = w.hide();
            }
        }
    }
}

/// The page passes on every click it gets.
#[tauri::command]
pub fn wheel_click(controller: tauri::State<Arc<Controller>>) {
    controller.on_click();
}

/// How far the cursor is from the window's middle, in logical pixels.
/// gesture::sample gives points on macOS and pixels elsewhere.
fn pointer_offset(w: &WebviewWindow, x: i32, y: i32) -> Option<(f64, f64)> {
    let (corner, size, scale) = (w.outer_position().ok()?, w.outer_size().ok()?, w.scale_factor().ok()?);
    let along = |cursor: i32, start: i32, length: u32| {
        let start = if DRAG_IN_POINTS { start as f64 / scale } else { start as f64 };
        from_centre(cursor as f64 - start, length, scale, DRAG_IN_POINTS)
    };
    Some((along(x, corner.x, size.width), along(y, corner.y, size.height)))
}

/// How far a drag position is from the window's middle along one side, in logical
/// pixels. `length` is that side in physical pixels.
fn from_centre(position: f64, length: u32, scale: f64, in_points: bool) -> f64 {
    let logical = if in_points { position } else { position / scale };
    logical - length as f64 / scale / 2.0
}

/// Centres the window on the cursor, kept inside the cursor's monitor. All in
/// points, as macOS counts them: gesture::sample and the monitor lookup use
/// points, while Tauri gives each monitor in that monitor's own pixels.
#[cfg(target_os = "macos")]
fn place_centered(w: &WebviewWindow, cursor_x: i32, cursor_y: i32) {
    let (Ok(size), Ok(scale)) = (w.outer_size(), w.scale_factor()) else { return };
    let size = size.to_logical::<f64>(scale);
    let (mut x, mut y) = (cursor_x as f64 - size.width / 2.0, cursor_y as f64 - size.height / 2.0);
    if let Ok(Some(monitor)) = w.monitor_from_point(cursor_x as f64, cursor_y as f64) {
        let start = monitor.position().to_logical::<f64>(monitor.scale_factor());
        let area = monitor.size().to_logical::<f64>(monitor.scale_factor());
        x = x.clamp(start.x, (start.x + area.width - size.width).max(start.x));
        y = y.clamp(start.y, (start.y + area.height - size.height).max(start.y));
    }
    let _ = w.set_position(LogicalPosition::new(x, y));
}

/// Centres the window on the cursor, kept inside the cursor's monitor.
#[cfg(not(target_os = "macos"))]
fn place_centered(w: &WebviewWindow, cursor_x: i32, cursor_y: i32) {
    // Twice: crossing onto a monitor with another DPI changes the window size.
    for _ in 0..2 {
        let Ok(size) = w.outer_size() else { return };
        let (width, height) = (size.width as i32, size.height as i32);
        let (mut x, mut y) = (cursor_x - width / 2, cursor_y - height / 2);
        if let Ok(Some(monitor)) = w.monitor_from_point(cursor_x as f64, cursor_y as f64) {
            let (mx, my) = (monitor.position().x, monitor.position().y);
            let (mw, mh) = (monitor.size().width as i32, monitor.size().height as i32);
            x = x.clamp(mx, (mx + mw - width).max(mx));
            y = y.clamp(my, (my + mh - height).max(my));
        }
        let _ = w.set_position(PhysicalPosition::new(x, y));
    }
}

/// What to offer. Empty if nothing is usable, for instance with a folder in the drag.
fn items_for(app: &AppHandle, paths: &[PathBuf]) -> Vec<Item> {
    let detected: Vec<Option<String>> = paths
        .iter()
        .map(|p| if p.is_file() { formats::format_of(p) } else { None })
        .collect();
    if detected.iter().any(Option::is_none) {
        return Vec::new();
    }
    let list: Vec<String> = detected.into_iter().flatten().collect();
    let found = app.state::<Arc<engines::Tools>>();
    let settings = app.state::<Arc<Store>>().get();
    let items = tools::offer(
        &list,
        &settings.tools,
        &settings.layout,
        &|from, to| engines::can_convert(&found, from, to),
        &|from, op| engines::can_process(&found, from, op),
        &|all| engines::can_combine(&found, all),
        inspect::ffprobe(&found).is_some(),
    );
    if items.iter().all(|item| item.disabled) {
        return Vec::new();
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The circle found when the cursor is exactly on each circle, for a 640-point
    /// wheel on a screen with this scale.
    fn found_under_cursor(count: usize, scale: f64, in_points: bool) -> Vec<Option<usize>> {
        let ring = ring(count);
        let side = (640.0 * scale) as u32;
        // What the system reports: points on macOS, pixels elsewhere.
        let reported = |offset: f64| (320.0 + offset) * if DRAG_IN_POINTS { 1.0 } else { scale };
        (0..count)
            .map(|i| {
                let (x, y) = ring.centre(i);
                ring.hit(
                    from_centre(reported(x), side, scale, in_points),
                    from_centre(reported(y), side, scale, in_points),
                )
            })
            .collect()
    }

    #[test]
    fn the_circle_under_the_cursor_is_the_one_found_at_every_screen_scale() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for count in 1..=16 {
                let expected: Vec<_> = (0..count).map(Some).collect();
                assert_eq!(found_under_cursor(count, scale, DRAG_IN_POINTS), expected, "{count} at {scale}x");
            }
        }
    }

    #[test]
    fn a_few_circles_keep_the_mockups_spacing() {
        let few = ring(7);
        assert_eq!(few.orbit, BASE_ORBIT);
        assert_eq!(few.circle, BASE_CIRCLE);
    }

    #[test]
    fn circles_never_overlap_or_leave_the_window() {
        for count in 1..=24 {
            let r = ring(count);
            assert!(r.orbit + r.circle <= LIMIT + 0.001, "{count} circles leave the window");
            assert!(r.disc <= 320.0, "{count} circles: disc {}", r.disc);
            assert!(r.orbit - r.circle > 40.0, "{count} circles reach the hub");
            if count >= 2 {
                let (a, b) = (r.centre(0), r.centre(1));
                let apart = (a.0 - b.0).hypot(a.1 - b.1);
                assert!(apart >= 2.0 * r.circle + GAP - 0.001, "{count} circles overlap");
            }
        }
    }

    #[test]
    fn circles_stay_a_usable_size_for_any_realistic_count() {
        assert_eq!(ring(11).circle, BASE_CIRCLE, "a JPG's usual set");
        assert!(ring(16).circle >= 40.0);
    }

    #[test]
    fn the_centre_and_the_gaps_are_not_circles() {
        let r = ring(8);
        assert_eq!(r.hit(0.0, 0.0), None);
        assert_eq!(r.hit(0.0, -300.0), None, "past the ring");
        let (a, b) = (r.centre(0), r.centre(1));
        assert_eq!(ring(3).hit(0.0, 165.0), None, "between circles on a sparse ring");
        assert!(r.hit((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0).is_some(), "tight rings forgive small misses");
    }

    #[test]
    fn circles_run_clockwise_from_the_top() {
        let r = ring(4);
        assert_eq!(r.hit(0.0, -r.orbit), Some(0));
        assert_eq!(r.hit(r.orbit, 0.0), Some(1));
        assert_eq!(r.hit(0.0, r.orbit), Some(2));
        assert_eq!(r.hit(-r.orbit, 0.0), Some(3));
    }

    #[test]
    fn every_circle_is_reachable_at_every_count() {
        for count in 1..=24 {
            let r = ring(count);
            for i in 0..count {
                let (x, y) = r.centre(i);
                assert_eq!(r.hit(x, y), Some(i), "{i} of {count}");
            }
        }
    }
}
