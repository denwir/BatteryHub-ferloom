//! Where the notification-area items (clock, bell...) start on a Windows 11 taskbar that has no
//! window for them. Windows 11 draws the secondary taskbars' clock in XAML, so there is no
//! `ClockButton` window to place the widget against; UI Automation still exposes those items
//! (automation id `SystemTrayIcon`) with their screen rectangles.
//!
//! UI Automation is asked from a worker thread (the widget's own window is a child of the taskbar,
//! so asking from the UI thread could wait on itself), and only when a taskbar is new, moved or
//! resized, when `taskbars_changed` says the main taskbar's notification area changed (the
//! notification bell appears on every taskbar at once and moves the clock), and every minute. The answer is
//! kept as a distance from the taskbar's right end, so it stays right while the taskbar is checked
//! again after a move or resize. When an answer arrives, `notify` gets `msg` so the widget can be
//! placed at once.
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, TreeScope_Descendants};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const REFRESH: Duration = Duration::from_secs(60);
/// A first answer normally takes well under a second; after this, give up waiting for it.
const FIRST_WAIT: Duration = Duration::from_secs(2);
const TRAY_ID: &str = "SystemTrayIcon";
/// A couple of pixels of slack for rounded UI Automation rectangles.
const EDGE_TOLERANCE: i32 = 2;

/// Leftmost (topmost on a vertical taskbar) *visible* `SystemTrayIcon` rectangle that actually lies
/// on `bar`. Windows 11 can expose collapsed or off-screen tray icons with rectangles far from the
/// clock; treating one of those as the start of the notification area would make the widget think
/// there is no room beside a taskbar that has plenty.
fn best_tray_edge(rects: &[(RECT, bool)], bar: RECT, vertical: bool) -> Option<i32> {
    rects
        .iter()
        .filter(|(_, offscreen)| !offscreen)
        .map(|(b, _)| b)
        .filter(|b| b.right > b.left && b.bottom > b.top)
        .filter(|b| {
            if vertical {
                b.top < bar.bottom && b.bottom > bar.top
                    && b.left >= bar.left - EDGE_TOLERANCE
                    && b.right <= bar.right + EDGE_TOLERANCE
            } else {
                b.left < bar.right && b.right > bar.left
                    && b.top >= bar.top - EDGE_TOLERANCE
                    && b.bottom <= bar.bottom + EDGE_TOLERANCE
            }
        })
        .map(|b| if vertical { b.top } else { b.left })
        .min()
}

/// Where a taskbar's notification area begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEdge {
    /// Screen x of the first notification-area item (screen y on a vertical taskbar).
    Known(i32),
    /// First check still running: keep the widget hidden for now.
    Pending,
    /// UI Automation did not tell: use an estimate.
    Unknown,
}

struct Entry {
    bar: (i32, i32, i32, i32),
    /// Distance of the first item from the taskbar's right end (bottom end when vertical).
    from_right: Option<i32>,
    at: Instant,
    /// Check again at the next call (the answer is kept until then).
    dirty: bool,
}

#[derive(Default)]
struct Cache {
    known: HashMap<isize, Entry>,
    /// First request for a taskbar not answered yet.
    asked: HashMap<isize, Instant>,
    /// Notification-area icons seen on each taskbar. Windows 11's privacy indicators (microphone,
    /// location, camera) come and go without moving `TrayNotifyWnd`; when that set changes, every
    /// cached tray edge must be checked again.
    tray: HashMap<isize, Vec<(i32, i32)>>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);

/// Where the notification area of `bar` (screen rectangle `bar_rect`) begins: its left edge, or its
/// top edge on a vertical taskbar. Starts a background check when the answer is missing, stale, or
/// the taskbar changed.
pub fn tray_left(bar: HWND, bar_rect: RECT, notify: HWND, msg: u32) -> TrayEdge {
    let key = bar.0 as isize;
    let r = (bar_rect.left, bar_rect.top, bar_rect.right, bar_rect.bottom);
    let vertical = r.3 - r.1 > r.2 - r.0;
    // The axis along the taskbar: (start, end) of the bar on it.
    let (lo, hi) = if vertical { (r.1, r.3) } else { (r.0, r.2) };
    let (edge, stale) = {
        let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let c = g.get_or_insert_with(Cache::default);
        match c.known.get(&key) {
            Some(e) => (e.from_right.map_or(TrayEdge::Unknown, |d| TrayEdge::Known(hi - d)), e.dirty || e.bar != r || e.at.elapsed() >= REFRESH),
            None => {
                let since = *c.asked.entry(key).or_insert_with(Instant::now);
                (if since.elapsed() < FIRST_WAIT { TrayEdge::Pending } else { TrayEdge::Unknown }, true)
            }
        }
    };
    if stale && !BUSY.swap(true, Ordering::SeqCst) {
        let notify = notify.0 as isize;
        std::thread::spawn(move || {
            let from_right = probe(key, bar_rect, vertical).filter(|x| *x > lo && *x < hi).map(|x| hi - x);
            {
                let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
                let c = g.get_or_insert_with(Cache::default);
                c.known.insert(key, Entry { bar: r, from_right, at: Instant::now(), dirty: false });
                c.known.retain(|_, e| e.at.elapsed() < REFRESH * 4);
                c.asked.remove(&key);
            }
            BUSY.store(false, Ordering::SeqCst);
            unsafe {
                let _ = PostMessageW(Some(HWND(notify as *mut _)), msg, WPARAM(0), LPARAM(0));
            }
        });
    }
    edge
}

/// The main taskbar's notification area changed size (e.g. the notification bell appeared or the
/// date got longer): check every taskbar again, keeping the current answers until then.
pub fn taskbars_changed() {
    let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = g.as_mut() {
        for e in c.known.values_mut() {
            e.dirty = true;
        }
    }
}

/// Leftmost (topmost when `vertical`) `SystemTrayIcon` element under the taskbar window `bar`.
fn probe(bar: isize, bar_rect: RECT, vertical: bool) -> Option<i32> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let found = (|| -> windows::core::Result<Option<i32>> {
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let root = uia.ElementFromHandle(HWND(bar as *mut _))?;
            let all = root.FindAll(TreeScope_Descendants, &uia.CreateTrueCondition()?)?;
            let mut rects = Vec::new();
            for i in 0..all.Length()? {
                let e = all.GetElement(i)?;
                if e.CurrentAutomationId().map(|s| s.to_string()).unwrap_or_default() != TRAY_ID {
                    continue;
                }
                let offscreen = e.CurrentIsOffscreen().map(|v| v.as_bool()).unwrap_or(false);
                rects.push((e.CurrentBoundingRectangle()?, offscreen));
            }
            Ok(best_tray_edge(&rects, bar_rect, vertical))
        })();
        if init {
            CoUninitialize();
        }
        found.ok().flatten()
    }
}

// ---- the taskbar's left end ("Widget position: left") ------------------------------------------

/// How often the items at the taskbar's left end are checked again (task buttons come and go).
const LEFT_REFRESH: Duration = Duration::from_secs(2);

struct LeftEntry {
    bar: (i32, i32, i32, i32),
    items: TaskbarItems,
    at: Instant,
    /// LEFT_GEN when it was checked.
    generation: u32,
}

#[derive(Clone, Default, PartialEq, Eq)]
struct TaskbarItems {
    /// The taskbar's items (left, right), screen x.
    buttons: Vec<(i32, i32)>,
    /// The Windows Widgets button (weather), which can sit next to the notification area.
    widgets: Vec<(i32, i32)>,
}

impl TaskbarItems {
    fn icons_end(mut self, bar_left: i32, limit: i32, exclude: &[(i32, i32)]) -> i32 {
        self.widgets.extend_from_slice(exclude);
        last_item_end(&self.buttons, bar_left, limit, &self.widgets)
    }
}

static LEFT: Mutex<Option<HashMap<isize, LeftEntry>>> = Mutex::new(None);
/// Taskbars being checked right now (one worker per taskbar).
static LEFT_BUSY: Mutex<Option<std::collections::HashSet<isize>>> = Mutex::new(None);
/// Raised by left_refresh_soon: answers from an earlier generation are checked again at once.
static LEFT_GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Makes the next left_content_end of every taskbar check it again (a window opened or closed).
pub fn left_refresh_soon() {
    LEFT_GEN.fetch_add(1, Ordering::SeqCst);
}

/// Screen x right after the items that start at the taskbar's left end: Start, search, task view
/// and the task buttons when they are aligned left, or the widgets (weather) button when the task
/// buttons are centred; the taskbar's own left edge when nothing starts there. None until the
/// first answer (then `notify` gets `msg`). Horizontal taskbars only.
pub fn left_content_end(bar: HWND, bar_rect: RECT, notify: HWND, msg: u32) -> Option<i32> {
    items(bar, bar_rect, notify, msg, LEFT_REFRESH).map(|v| left_chain_end(&v.buttons, bar_rect.left, bar_rect.bottom - bar_rect.top))
}

/// Screen x right after the last of the taskbar's items before `limit` (the notification area):
/// the end of the task buttons wherever they are (left or centred). The Windows Widgets button
/// and items overlapping `exclude` (other programs' widgets, screen x) are skipped.
/// None until the first answer.
pub fn icons_end(bar: HWND, bar_rect: RECT, limit: i32, exclude: &[(i32, i32)], notify: HWND, msg: u32) -> Option<i32> {
    items(bar, bar_rect, notify, msg, LEFT_REFRESH).map(|v| v.icons_end(bar_rect.left, limit, exclude))
}

/// Screen x where the taskbar's icons start: the first item after the items at the taskbar's left
/// end (with centred icons, the first centred one), before `limit`; items over `exclude` don't
/// count. None until the first answer.
pub fn icons_start(bar: HWND, bar_rect: RECT, limit: i32, exclude: &[(i32, i32)], notify: HWND, msg: u32) -> Option<i32> {
    items(bar, bar_rect, notify, msg, LEFT_REFRESH).map(|v| first_item_start(&v.buttons, bar_rect.left, bar_rect.bottom - bar_rect.top, limit, exclude))
}

/// Screen x spans of the Windows Widgets button. None until the taskbar has been probed.
pub fn widgets_spans(bar: HWND, bar_rect: RECT, notify: HWND, msg: u32, max_age: Duration) -> Option<Vec<(i32, i32)>> {
    items(bar, bar_rect, notify, msg, max_age).map(|v| v.widgets)
}

/// The left end of the first item after the run at the taskbar's left end (see left_chain_end)
/// and before `limit`, skipping those over `exclude`; the end of that run when there is none.
pub fn first_item_start(items: &[(i32, i32)], bar_left: i32, bar_h: i32, limit: i32, exclude: &[(i32, i32)]) -> i32 {
    let chain = left_chain_end(items, bar_left, bar_h);
    items
        .iter()
        .filter(|&&(l, r)| l >= chain && r <= limit && r > l && !exclude.iter().any(|&(a, b)| l < b && r > a))
        .map(|&(l, _)| l)
        .min()
        .unwrap_or(chain)
}

/// The right end of the last item ending at or before `limit`, skipping those over `exclude`;
/// `bar_left` when there is none.
pub fn last_item_end(items: &[(i32, i32)], bar_left: i32, limit: i32, exclude: &[(i32, i32)]) -> i32 {
    items
        .iter()
        .filter(|&&(l, r)| r <= limit && r > l && !exclude.iter().any(|&(a, b)| l < b && r > a))
        .map(|&(_, r)| r)
        .max()
        .unwrap_or(bar_left)
}

/// Whether the span `x0..x1` (screen x) of the taskbar `bar` is free of its items (task buttons,
/// Start, search, widgets...): Some(false) when the widget would cover one of them. None until the
/// first answer. Checked again after `max_age`, and after `left_refresh_soon` (a window opened or
/// closed). Horizontal taskbars only.
///
/// `shown`: the widget is on this taskbar now. It is then hidden only on a fresh answer: an
/// older one is checked again first (the widget got wider, or an item was there only for a
/// moment), and the widget stays meanwhile, instead of being hidden until `max_age` is up.
#[allow(clippy::too_many_arguments)]
pub fn room(bar: HWND, bar_rect: RECT, x0: i32, x1: i32, notify: HWND, msg: u32, max_age: Duration, shown: bool) -> Option<bool> {
    let v = items(bar, bar_rect, notify, msg, max_age)?.buttons;
    if has_room(&v, x0, x1) {
        return Some(true);
    }
    let blockers: Vec<_> = v.iter().filter(|&&(l, r)| l < x1 && r > x0).collect();
    if shown {
        let key = bar.0 as isize;
        let generation = LEFT_GEN.load(Ordering::SeqCst);
        let checked = LEFT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&key)).map(|e| (e.at.elapsed(), e.generation));
        if let Some((age, g)) = checked
            && (age > ROOM_CONFIRM || g != generation)
        {
            if g == generation {
                crate::util::debug_log(|| format!("room {x0}..{x1}: covers {blockers:?} ({}s old), checking again", age.as_secs()));
                left_refresh_soon();
                let _ = items(bar, bar_rect, notify, msg, max_age);
            }
            return Some(true);
        }
    }
    crate::util::debug_log(|| format!("room {x0}..{x1}: no room (shown={shown}), covers {blockers:?}"));
    if !shown {
        // Hidden for lack of room: checked again every few seconds (not only after `max_age`), so
        // something that covered the place only for a moment doesn't hide the widget for a minute.
        let key = bar.0 as isize;
        let generation = LEFT_GEN.load(Ordering::SeqCst);
        let checked = LEFT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&key)).map(|e| (e.at.elapsed(), e.generation));
        if let Some((age, g)) = checked
            && age > ROOM_HIDDEN_RECHECK
            && g == generation
        {
            left_refresh_soon();
            let _ = items(bar, bar_rect, notify, msg, max_age);
        }
    }
    Some(false)
}

/// How often a widget hidden for lack of room checks again whether it fits (see `room`).
const ROOM_HIDDEN_RECHECK: Duration = Duration::from_secs(5);

/// How recent a "no room" answer must be to hide a widget that is shown (see `room`).
const ROOM_CONFIRM: Duration = Duration::from_secs(3);

/// No item overlaps `x0..x1`.
pub fn has_room(items: &[(i32, i32)], x0: i32, x1: i32) -> bool {
    !items.iter().any(|&(l, r)| l < x1 && r > x0)
}

/// The taskbar's items (left, right) in screen x, from UI Automation on a worker thread (one per
/// taskbar); None until the first answer, then `notify` gets `msg` whenever they change.
fn items(bar: HWND, bar_rect: RECT, notify: HWND, msg: u32, max_age: Duration) -> Option<TaskbarItems> {
    let key = bar.0 as isize;
    let r = (bar_rect.left, bar_rect.top, bar_rect.right, bar_rect.bottom);
    let generation = LEFT_GEN.load(Ordering::SeqCst);
    let (known, stale) = {
        let mut g = LEFT.lock().unwrap_or_else(|e| e.into_inner());
        let m = g.get_or_insert_with(HashMap::new);
        match m.get(&key) {
            Some(e) if e.bar == r => (Some(e.items.clone()), e.at.elapsed() >= max_age || e.generation != generation),
            _ => (None, true),
        }
    };
    let start = stale && LEFT_BUSY.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(key);
    if start {
        let notify = notify.0 as isize;
        std::thread::spawn(move || {
            let ProbedItems { mut labelled, mut tray, mut widgets } = probe_items(key).unwrap_or_default();
            labelled.sort();
            tray.sort();
            widgets.sort_unstable();
            widgets.dedup();
            let items = TaskbarItems { buttons: labelled.iter().map(|&(l, r, _)| (l, r)).collect(), widgets };
            let changed = {
                let mut g = LEFT.lock().unwrap_or_else(|e| e.into_inner());
                let m = g.get_or_insert_with(HashMap::new);
                let old = m.insert(key, LeftEntry { bar: r, items: items.clone(), at: Instant::now(), generation });
                m.retain(|_, e| e.at.elapsed() < Duration::from_secs(600));
                old.is_none_or(|o| o.items != items || o.bar != r)
            };
            // A microphone / location / camera icon can appear without any task button changing.
            // Every cached tray edge is then out of date, including the other monitors'.
            let tray_changed = {
                let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
                let c = g.get_or_insert_with(Cache::default);
                let old = c.tray.insert(key, tray.clone());
                old.is_none_or(|o| o != tray.clone())
            };
            if tray_changed {
                taskbars_changed();
            }
            if let Some(b) = LEFT_BUSY.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                b.remove(&key);
            }
            if changed || tray_changed {
                crate::util::debug_log(|| format!("taskbar {key:X} items: {labelled:?}, tray: {tray:?}"));
                unsafe {
                    let _ = PostMessageW(Some(HWND(notify as *mut _)), msg, WPARAM(0), LPARAM(0));
                }
            }
        });
    }
    known
}

/// From the taskbar's items (left, right), sorted or not: the end of the run of items that starts
/// at the taskbar's left edge (within one taskbar height of it), gaps up to a quarter of the height
/// allowed; `bar_left` when no item starts there.
pub fn left_chain_end(items: &[(i32, i32)], bar_left: i32, bar_h: i32) -> i32 {
    let mut v: Vec<(i32, i32)> = items.to_vec();
    v.sort();
    let Some(&(first, mut end)) = v.first() else { return bar_left };
    if first - bar_left > bar_h {
        return bar_left;
    }
    for &(l, r) in &v[1..] {
        if l > end + bar_h / 4 {
            break;
        }
        end = end.max(r);
    }
    end
}

#[derive(Default)]
struct ProbedItems {
    labelled: Vec<(i32, i32, String)>,
    tray: Vec<(i32, i32)>,
    widgets: Vec<(i32, i32)>,
}

/// The taskbar's buttons, tray icons and Widgets button, as (left, right) in screen x.
fn probe_items(bar: isize) -> Option<ProbedItems> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let found = (|| -> windows::core::Result<ProbedItems> {
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let root = uia.ElementFromHandle(HWND(bar as *mut _))?;
            let rb = root.CurrentBoundingRectangle()?;
            let width = rb.right - rb.left;
            let all = root.FindAll(TreeScope_Descendants, &uia.CreateTrueCondition()?)?;
            let mut out = Vec::new();
            let mut tray = Vec::new();
            let mut widgets = Vec::new();
            for i in 0..all.Length()? {
                let e = all.GetElement(i)?;
                let b = e.CurrentBoundingRectangle()?;
                if b.right <= b.left || b.bottom <= b.top || (b.right - b.left) * 3 > width {
                    continue;
                }
                // A collapsed or clipped item still reports a rectangle. It is not on the
                // taskbar, so it must not make us think there is no room for the widget.
                if e.CurrentIsOffscreen().map(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                // UI Automation also exposes XAML elements reaching outside the taskbar window.
                // They are not buttons competing for the widget's place.
                if b.right <= rb.left || b.left >= rb.right || b.bottom <= rb.top || b.top >= rb.bottom {
                    continue;
                }
                let id = e.CurrentAutomationId().map(|s| s.to_string()).unwrap_or_default();
                let class = e.CurrentClassName().map(|s| s.to_string()).unwrap_or_default();
                // Our own widget (whatever its class reads as) never counts as something in its way.
                if e.CurrentProcessId().is_ok_and(|p| p as u32 == std::process::id()) {
                    continue;
                }
                if matches!(id.as_str(), "AugmentedEntryPointButton" | "WidgetsButton")
                    || matches!(class.as_str(), "AugmentedEntryPointButton" | "Taskbar.AugmentedEntryPointButton")
                {
                    widgets.push((b.left, b.right));
                }
                // A system-tray icon is not a task button. Remember its place as well: privacy
                // indicators appear and disappear without moving the tray window, and a cached tray
                // edge from before the change would put the widget in the wrong place.
                if id == TRAY_ID || id.starts_with("SystemTray") || class.starts_with("SystemTray") {
                    tray.push((b.left, b.right));
                    continue;
                }
                if class.starts_with("BatteryHub") || matches!(class.as_str(), "TrayNotifyWnd" | "ReBarWindow32" | "MSTaskSwWClass" | "MSTaskListWClass") {
                    continue;
                }
                // Class / automation id / name: what covered the widget, in the log (BH_DEBUG).
                let label = if crate::util::debug_on() {
                    let name = e.CurrentName().map(|s| s.to_string()).unwrap_or_default();
                    format!("{class}/{id}/{}", name.chars().take(30).collect::<String>())
                } else {
                    String::new()
                };
                out.push((b.left, b.right, label));
            }
            drop_inside_tray(&mut out, &tray);
            Ok(ProbedItems { labelled: out, tray, widgets })
        })();
        if init {
            CoUninitialize();
        }
        found.ok()
    }
}

/// Removes the items lying inside a notification-area element: a third-party tray icon holds an
/// `Image` with no id of its own, which would count as something in the widget's way whenever the
/// notification area changes width (#822).
fn drop_inside_tray(items: &mut Vec<(i32, i32, String)>, tray: &[(i32, i32)]) {
    items.retain(|&(l, r, _)| !tray.iter().any(|&(a, b)| l >= a - EDGE_TOLERANCE && r <= b + EDGE_TOLERANCE));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_inside_tray_icons_are_not_items() {
        let mut items: Vec<(i32, i32, String)> = [(407, 451), (1115, 1131), (1090, 1130)].map(|(l, r)| (l, r, String::new())).into();
        drop_inside_tray(&mut items, &[(1107, 1139)]);
        // The task button and an item only partly over the icon stay.
        assert_eq!(items.iter().map(|i| (i.0, i.1)).collect::<Vec<_>>(), [(407, 451), (1090, 1130)]);
    }

    #[test]
    fn tray_edge_ignores_offscreen_and_outside_rectangles() {
        let bar = RECT { left: 0, top: 1000, right: 1920, bottom: 1048 };
        let visible = (RECT { left: 1800, top: 1004, right: 1840, bottom: 1044 }, false);
        let clock = (RECT { left: 1850, top: 1004, right: 1910, bottom: 1044 }, false);
        let collapsed = (RECT { left: 0, top: 1004, right: 20, bottom: 1044 }, true);
        let outside = (RECT { left: 500, top: 2000, right: 540, bottom: 2040 }, false);
        assert_eq!(best_tray_edge(&[clock, visible], bar, false), Some(1800));
        assert_eq!(best_tray_edge(&[collapsed, visible, outside], bar, false), Some(1800));
        assert_eq!(best_tray_edge(&[collapsed, outside], bar, false), None);
    }

    #[test]
    fn end_of_the_icons() {
        // Centred task buttons, the tray from 1700: the widget goes after the last button.
        let items = [(12, 160), (700, 744), (744, 788), (1700, 1740)];
        assert_eq!(last_item_end(&items, 0, 1700, &[]), 788);
        // Another program's widget at 1500..1600 doesn't count.
        assert_eq!(last_item_end(&[(700, 788), (1500, 1600)], 0, 1700, &[(1500, 1600)]), 788);
        assert_eq!(last_item_end(&[], 0, 1700, &[]), 0);
    }

    #[test]
    fn weather_next_to_the_tray_is_not_the_last_task_button() {
        let weather = (2836, 2988);
        let buttons = vec![(895, 939), weather, (2844, 2980), (2847, 2871)];
        assert!(has_room(&buttons, 945, 1165));
        assert_eq!(TaskbarItems { buttons, widgets: vec![weather] }.icons_end(0, 3000, &[]), 939);
    }

    #[test]
    fn start_of_the_icons() {
        // Widgets button at the left end, centred icons from 700, the tray from 1700.
        let items = [(0, 160), (700, 744), (744, 788), (1700, 1740)];
        assert_eq!(first_item_start(&items, 0, 48, 1700, &[]), 700);
        // Nothing centred: the end of the left run.
        assert_eq!(first_item_start(&[(0, 55), (55, 99)], 0, 48, 1700, &[]), 99);
    }

    #[test]
    fn room_beside_items() {
        let items = [(0, 55), (700, 744), (744, 788)];
        assert!(has_room(&items, 1500, 1600));
        assert!(!has_room(&items, 760, 860));
        assert!(has_room(&items, 788, 900));
    }

    #[test]
    fn left_chain() {
        // Icons aligned left: Start, task view, task buttons; the tray far right is not reached.
        let left = [(0, 55), (55, 99), (99, 143), (143, 187), (1699, 1731)];
        assert_eq!(left_chain_end(&left, 0, 48), 187);
        // Centred icons, nothing at the left end.
        assert_eq!(left_chain_end(&[(700, 744), (744, 788)], 0, 48), 0);
        // Centred icons with the widgets (weather) button at the left end.
        assert_eq!(left_chain_end(&[(700, 744), (12, 160)], 0, 48), 160);
        // A second monitor's taskbar to the left of the main one.
        assert_eq!(left_chain_end(&[(-1920, -1876), (-1876, -1832)], -1920, 48), -1832);
        assert_eq!(left_chain_end(&[], 5, 48), 5);
    }
}
