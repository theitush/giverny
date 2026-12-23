//! Opening where the window was, on Windows.
//!
//! The place is read from and given to Win32 directly, in physical pixels:
//! egui's logical points mean a different spot on every monitor with its own
//! scale, and winit reports neither where a maximised or minimised window
//! goes back to nor that a minimised one was maximised. It is applied while
//! the window is still hidden, between its creation and its first frame, so
//! nothing is seen to move.
//!
//! The monitors may have changed since. A window whose title bar can still be
//! grabbed stays exactly where it was; any other is brought onto the nearest
//! monitor there is ([`fit`]).
//!
//! Elsewhere all of this does nothing: Wayland places windows itself, and
//! WSLg has its own way ([`crate::titlebar`]).

use std::sync::Arc;

use giverny_core::state::Layout;
use winit::window::Window;

/// The smallest the window gets, in logical points.
pub const MIN_SIZE: [f32; 2] = [640.0, 400.0];

/// Before the first window opens: where it should. Whether [`opened`] will
/// place it, maximising included, rather than the viewport builder.
pub fn install(layout: &Layout) -> bool {
    #[cfg(windows)]
    return imp::install(layout);
    #[cfg(not(windows))]
    {
        let _ = layout;
        false
    }
}

/// eframe opened a window, still hidden. The first is the one to place.
pub fn opened(window: &Arc<Window>) {
    #[cfg(windows)]
    imp::opened(window);
    #[cfg(not(windows))]
    let _ = window;
}

/// Bring `layout` up to date with where the first window is now, and whether
/// it is maximised (or would be again, once no longer minimised).
pub fn track(layout: &mut Layout) {
    #[cfg(windows)]
    imp::track(layout);
    #[cfg(not(windows))]
    let _ = layout;
}

#[cfg(any(windows, test))]
use geometry::*;

#[cfg(any(windows, test))]
mod geometry {
    use giverny_core::state::WindowPlace;

    /// A rectangle on the virtual desktop, in physical pixels. The primary
    /// monitor's corner is the origin, so coordinates can be negative.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Rect {
        pub x: i32,
        pub y: i32,
        pub w: i32,
        pub h: i32,
    }

    impl From<[i32; 4]> for Rect {
        fn from([x, y, w, h]: [i32; 4]) -> Self {
            Rect { x, y, w, h }
        }
    }

    impl From<Rect> for [i32; 4] {
        fn from(r: Rect) -> Self {
            [r.x, r.y, r.w, r.h]
        }
    }

    impl Rect {
        /// Width and height shared with `other`; zero when they do not meet.
        fn shared(&self, other: &Rect) -> (i32, i32) {
            let along = |a: i32, a_len: i32, b: i32, b_len: i32| {
                ((a + a_len).min(b + b_len) - a.max(b)).max(0)
            };
            (
                along(self.x, self.w, other.x, other.w),
                along(self.y, self.h, other.y, other.h),
            )
        }

        fn overlap(&self, other: &Rect) -> i64 {
            let (w, h) = self.shared(other);
            i64::from(w) * i64::from(h)
        }

        /// Squared distance from this one's centre to the nearest point of
        /// `other`.
        fn distance(&self, other: &Rect) -> i64 {
            let off = |c: i32, start: i32, len: i32| i64::from(c - c.clamp(start, start + len));
            let dx = off(self.x + self.w / 2, other.x, other.w);
            let dy = off(self.y + self.h / 2, other.y, other.h);
            dx * dx + dy * dy
        }

        /// Shrunk to fit `area` where larger, and moved inside it.
        fn inside(&self, area: &Rect) -> Rect {
            let (w, h) = (self.w.min(area.w), self.h.min(area.h));
            Rect {
                x: self.x.clamp(area.x, area.x + area.w - w),
                y: self.y.clamp(area.y, area.y + area.h - h),
                w,
                h,
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Monitor {
        pub full: Rect,
        /// `full` less the taskbar.
        pub work: Rect,
        pub dpi: u32,
    }

    /// The saved rectangle, unless it is one no window could have had.
    pub fn sane(place: &WindowPlace) -> Option<Rect> {
        plausible(place.rect)
    }

    fn plausible(rect: [i32; 4]) -> Option<Rect> {
        let r = Rect::from(rect);
        let size = 100..=30_000;
        let at = -100_000..=100_000;
        (size.contains(&r.w) && size.contains(&r.h) && at.contains(&r.x) && at.contains(&r.y))
            .then_some(r)
    }

    /// Can a window at `r` be dragged by its title bar on `m`? Its caption
    /// buttons do not count: they cannot be dragged by.
    fn grabbable(r: &Rect, m: &Monitor) -> bool {
        let scaled = |points: i32| points * m.dpi as i32 / 96;
        let bar = Rect {
            w: r.w - scaled(140),
            h: scaled(32),
            ..*r
        };
        let (w, h) = bar.shared(&m.work);
        w >= scaled(100) && h >= scaled(16)
    }

    /// The monitor most of `r` is on, or else the nearest: the one Windows
    /// takes a window to be on.
    fn monitor_of<'a>(r: &Rect, monitors: &'a [Monitor]) -> Option<&'a Monitor> {
        monitors
            .iter()
            .min_by_key(|m| (-r.overlap(&m.full), r.distance(&m.full)))
    }

    /// Where a window saved at `place` goes on the monitors there are now.
    /// `None` leaves it to Windows.
    ///
    /// For a maximised window this is the rectangle it un-maximises to,
    /// always mostly on the monitor it was maximised on, since that is the
    /// one Windows will maximise it on.
    pub fn fit(place: &WindowPlace, maximized: bool, monitors: &[Monitor]) -> Option<Rect> {
        let mut r = sane(place)?;
        if !monitors.iter().any(|m| grabbable(&r, m)) {
            let m = monitor_of(&r, monitors)?;
            // As large to the eye as it was, as Windows itself does it for a
            // window taken to a monitor of another scale.
            if (48..=960).contains(&place.dpi) && m.dpi != place.dpi {
                let scaled =
                    |v: i32| (i64::from(v) * i64::from(m.dpi) / i64::from(place.dpi)) as i32;
                (r.w, r.h) = (scaled(r.w), scaled(r.h));
            }
            r = r.inside(&m.work);
        }
        if maximized && let Some(on) = place.maximized_on.and_then(plausible) {
            let target = monitors
                .iter()
                .find(|m| m.full == on)
                .or_else(|| monitor_of(&on, monitors))?;
            let from = monitor_of(&r, monitors)?;
            if from != target {
                r.x += target.full.x - from.full.x;
                r.y += target.full.y - from.full.y;
                r = r.inside(&target.work);
            }
        }
        Some(r)
    }
}

#[cfg(windows)]
mod imp {
    use std::mem::size_of;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::{Arc, Mutex};

    use giverny_core::state::{Layout, WindowPlace};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
        MonitorFromWindow,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, GetWindowLongW, GetWindowPlacement, GetWindowRect, SW_SHOWMAXIMIZED,
        SW_SHOWMINIMIZED, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos, WINDOWPLACEMENT,
        WPF_RESTORETOMAXIMIZED, WS_CAPTION,
    };
    use windows::core::BOOL;
    use winit::dpi::LogicalSize;
    use winit::window::Window;

    use super::{MIN_SIZE, Monitor, Rect, fit, sane};

    /// Where to put the first window, and whether maximised.
    static WANTED: Mutex<Option<(WindowPlace, bool)>> = Mutex::new(None);
    /// The first window has been opened.
    static OPENED: AtomicBool = AtomicBool::new(false);
    /// Its handle.
    static HANDLE: AtomicIsize = AtomicIsize::new(0);
    /// The rectangle Windows would restore it to, when it was last seen
    /// neither maximised nor minimised.
    static RESTORES_TO: Mutex<Option<Rect>> = Mutex::new(None);

    pub fn install(layout: &Layout) -> bool {
        let wanted = layout
            .place
            .filter(|p| sane(p).is_some())
            .map(|p| (p, layout.maximized));
        *WANTED.lock().unwrap_or_else(|e| e.into_inner()) = wanted;
        wanted.is_some()
    }

    pub fn opened(window: &Arc<Window>) {
        if OPENED.swap(true, Ordering::Relaxed) {
            return;
        }
        let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|h| h.as_raw()) else {
            return;
        };
        let hwnd = HWND(handle.hwnd.get() as *mut _);
        HANDLE.store(handle.hwnd.get(), Ordering::Relaxed);
        let wanted = WANTED.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some((place, maximized)) = wanted else {
            return;
        };
        match fit(&place, maximized, &monitors()) {
            Some(rect) => {
                // eframe fixed the minimum in pixels of the monitor the
                // window was created on, which can be more than the saved
                // size on another. In points it follows the window.
                let [w, h] = MIN_SIZE;
                window.set_min_inner_size(Some(LogicalSize::new(w, h)));
                put(hwnd, rect);
                tracing::info!("window: back at {rect:?} (saved {place:?})");
            }
            None => tracing::warn!("window: no monitor to put {place:?} on"),
        }
        if maximized {
            maximize_hidden(window, hwnd);
        }
    }

    /// Crossing to a monitor of another scale makes winit resize the window
    /// to match, so ask again until it is where it was asked to be.
    fn put(hwnd: HWND, rect: Rect) {
        for _ in 0..3 {
            // SAFETY: a live window of this thread.
            let asked = unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    rect.x,
                    rect.y,
                    rect.w,
                    rect.h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            if let Err(err) = asked {
                tracing::warn!("window: cannot be moved: {err}");
                return;
            }
            if window_rect(hwnd) == Some(rect) {
                return;
            }
        }
        tracing::warn!("window: asked for {rect:?}, is at {:?}", window_rect(hwnd));
    }

    /// Maximise without a flash: winit has to show a window to maximise it,
    /// so it is cloaked meanwhile, as egui-winit does for one that is created
    /// maximised.
    fn maximize_hidden(window: &Window, hwnd: HWND) {
        let cloak = |on: bool| {
            let value = BOOL::from(on);
            // SAFETY: a live window, and a BOOL as this attribute takes.
            unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_CLOAK,
                    (&raw const value).cast(),
                    size_of::<BOOL>() as u32,
                )
            }
        };
        let cloaked = cloak(true).is_ok();
        window.set_maximized(true);
        if cloaked {
            let _ = cloak(false);
        }
    }

    pub fn track(layout: &mut Layout) {
        let handle = HANDLE.load(Ordering::Relaxed);
        if handle == 0 {
            return;
        }
        let hwnd = HWND(handle as *mut _);
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: plain reads; on a window already gone they fail or read 0.
        let (style, dpi) = unsafe {
            if GetWindowPlacement(hwnd, &mut wp).is_err() {
                return;
            }
            (
                GetWindowLongW(hwnd, GWL_STYLE) as u32,
                GetDpiForWindow(hwnd),
            )
        };
        // Fullscreen covers its monitor, which is no place to come back to.
        if style & WS_CAPTION.0 != WS_CAPTION.0 {
            return;
        }
        let Some(monitor) = monitor(
            // SAFETY: as above.
            unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) },
        ) else {
            return;
        };
        // Win32 gives this one relative to the monitor's work area.
        let mut restores_to = rect(wp.rcNormalPosition);
        restores_to.x += monitor.work.x - monitor.full.x;
        restores_to.y += monitor.work.y - monitor.full.y;

        let mut last = RESTORES_TO.lock().unwrap_or_else(|e| e.into_inner());
        let shown = wp.showCmd;
        if shown == SW_SHOWMINIMIZED.0 as u32 {
            layout.maximized = wp.flags.contains(WPF_RESTORETOMAXIMIZED);
            // Seen where it was before it was minimised, unless it moved
            // since: a move alone draws no frame. What was seen is better
            // where it can be used, since for a snapped window Windows gives
            // the place before the snap.
            if layout.place.is_some() && *last == Some(restores_to) {
                return;
            }
            let place = layout.place.get_or_insert_default();
            place.rect = restores_to.into();
            if place.dpi == 0 {
                place.dpi = dpi;
            }
        } else if shown == SW_SHOWMAXIMIZED.0 as u32 {
            layout.maximized = true;
            layout.place = Some(WindowPlace {
                rect: restores_to.into(),
                dpi,
                maximized_on: Some(monitor.full.into()),
            });
        } else if let Some(at) = window_rect(hwnd) {
            layout.maximized = false;
            layout.place = Some(WindowPlace {
                rect: at.into(),
                dpi,
                maximized_on: None,
            });
        }
        *last = Some(restores_to);
    }

    fn rect(r: RECT) -> Rect {
        Rect {
            x: r.left,
            y: r.top,
            w: r.right - r.left,
            h: r.bottom - r.top,
        }
    }

    fn window_rect(hwnd: HWND) -> Option<Rect> {
        let mut r = RECT::default();
        // SAFETY: writes the one RECT it is given.
        unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
        Some(rect(r))
    }

    fn monitor(handle: HMONITOR) -> Option<Monitor> {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (mut dpi, mut dpi_y) = (96, 96);
        // SAFETY: both only write what they are given.
        unsafe {
            if !GetMonitorInfoW(handle, &mut info).as_bool() {
                return None;
            }
            let _ = GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        }
        Some(Monitor {
            full: rect(info.rcMonitor),
            work: rect(info.rcWork),
            dpi,
        })
    }

    fn monitors() -> Vec<Monitor> {
        unsafe extern "system" fn each(
            handle: HMONITOR,
            _: HDC,
            _: *mut RECT,
            found: LPARAM,
        ) -> BOOL {
            // SAFETY: the vector below, for as long as the call lasts.
            let found = unsafe { &mut *(found.0 as *mut Vec<Monitor>) };
            found.extend(monitor(handle));
            true.into()
        }
        let mut found: Vec<Monitor> = Vec::new();
        // SAFETY: calls `each` only before it returns.
        let _ =
            unsafe { EnumDisplayMonitors(None, None, Some(each), LPARAM(&raw mut found as isize)) };
        found
    }
}

#[cfg(test)]
mod tests {
    use giverny_core::state::WindowPlace;

    use super::*;

    fn monitor(full: [i32; 4], taskbar: i32, dpi: u32) -> Monitor {
        let [x, y, w, h] = full;
        Monitor {
            full: full.into(),
            work: [x, y, w, h - taskbar].into(),
            dpi,
        }
    }

    fn laptop() -> Monitor {
        monitor([0, 0, 2880, 1800], 84, 168)
    }

    fn external() -> Monitor {
        monitor([2880, 0, 2560, 1080], 48, 96)
    }

    fn at(rect: [i32; 4], dpi: u32) -> WindowPlace {
        WindowPlace {
            rect,
            dpi,
            maximized_on: None,
        }
    }

    fn fitted(place: WindowPlace, monitors: &[Monitor]) -> Option<[i32; 4]> {
        fit(&place, false, monitors).map(Into::into)
    }

    #[test]
    fn a_window_in_reach_is_left_alone() {
        let both = [laptop(), external()];
        for rect in [
            [300, 200, 1600, 1000],
            [3000, 100, 1200, 800],
            // Snapped to an edge: the invisible border hangs over it.
            [-12, 0, 1464, 1728],
            // Across both, and over the bottom.
            [2400, 700, 1200, 900],
            // Mostly off to the left, with a piece of the title bar in reach.
            [-900, 300, 1500, 900],
        ] {
            assert_eq!(fitted(at(rect, 96), &both), Some(rect));
        }
    }

    #[test]
    fn negative_coordinates_are_places_too() {
        let above = monitor([200, -1080, 1920, 1080], 48, 96);
        let left = monitor([-2560, 300, 2560, 1080], 48, 96);
        let all = [laptop(), above, left];
        for rect in [[400, -1000, 1000, 700], [-2500, 350, 1300, 900]] {
            assert_eq!(fitted(at(rect, 96), &all), Some(rect));
        }
        // And without those monitors they are out of reach.
        assert_eq!(
            fitted(at([400, -1000, 1000, 700], 168), &[laptop()]),
            Some([400, 0, 1000, 700])
        );
        assert_eq!(
            fitted(at([-2500, 350, 1300, 900], 168), &[laptop()]),
            Some([0, 350, 1300, 900])
        );
    }

    #[test]
    fn a_monitor_that_is_gone_sends_it_to_the_nearest() {
        // As large to the eye on the laptop's scale: 1.75 times the pixels.
        assert_eq!(
            fitted(at([3000, 100, 1200, 800], 96), &[laptop()]),
            Some([780, 100, 2100, 1400])
        );
        // Nearest, not first.
        let far = monitor([-1920, 0, 1920, 1080], 48, 96);
        assert_eq!(
            fitted(at([3000, 100, 1200, 800], 168), &[far, laptop()]),
            Some([1680, 100, 1200, 800])
        );
    }

    #[test]
    fn a_monitor_that_moved_or_shrank() {
        // The external one went from the right to above.
        let above = monitor([0, -1080, 2560, 1080], 48, 96);
        assert_eq!(
            fitted(at([3000, 200, 1200, 800], 168), &[laptop(), above]),
            Some([1680, 200, 1200, 800])
        );
        // A smaller one in its place, and the window past its edge.
        let small = monitor([2880, 0, 1280, 720], 48, 96);
        assert_eq!(
            fitted(at([4300, 100, 1400, 900], 96), &[laptop(), small]),
            Some([2880, 0, 1280, 672]),
            "shrunk to the work area"
        );
    }

    #[test]
    fn a_title_bar_under_an_edge_is_out_of_reach() {
        // Above the top, and behind the taskbar at the bottom.
        assert_eq!(
            fitted(at([300, -40, 1600, 1000], 168), &[laptop()]),
            Some([300, 0, 1600, 1000])
        );
        assert_eq!(
            fitted(at([300, 1720, 1600, 1000], 168), &[laptop()]),
            Some([300, 716, 1600, 1000])
        );
        // A taskbar along the top.
        let top = Monitor {
            work: [0, 84, 2880, 1716].into(),
            ..laptop()
        };
        assert_eq!(
            fitted(at([300, 10, 1600, 1000], 168), &[top]),
            Some([300, 84, 1600, 1000])
        );
        // Only its caption buttons in sight: nothing to drag it by.
        assert_eq!(
            fitted(at([-1400, 300, 1600, 1000], 168), &[laptop()]),
            Some([0, 300, 1600, 1000])
        );
    }

    #[test]
    fn maximised_goes_back_to_its_own_monitor() {
        let both = [laptop(), external()];
        let maximised = |rect, on| WindowPlace {
            maximized_on: Some(on),
            ..at(rect, 96)
        };
        let fit = |p, m: &[Monitor]| fit(&p, true, m).map(<[i32; 4]>::from);
        let on_external = external().full.into();
        assert_eq!(
            fit(maximised([3000, 100, 1200, 800], on_external), &both),
            Some([3000, 100, 1200, 800]),
            "un-maximises to the old spot"
        );
        // Un-maximises to a spot on another monitor than it is maximised on:
        // the same spot on that one, or Windows would maximise it here.
        assert_eq!(
            fit(maximised([300, 100, 1200, 800], on_external), &both),
            Some([3180, 100, 1200, 800])
        );
        // Its monitor gone: on what is left.
        let r = fit(maximised([3000, 100, 1200, 800], on_external), &[laptop()]);
        assert_eq!(r, Some([780, 100, 2100, 1400]));
    }

    #[test]
    fn nonsense_is_left_to_windows() {
        let both = [laptop(), external()];
        for rect in [
            [0, 0, 0, 0],
            [0, 0, -500, 700],
            [0, 0, 20, 20],
            [i32::MAX, 0, 1200, 800],
            [0, i32::MIN, 1200, 800],
            [0, 0, i32::MAX, i32::MAX],
        ] {
            assert_eq!(fitted(at(rect, 96), &both), None, "{rect:?}");
        }
        assert_eq!(fitted(at([0, 0, 1200, 800], 96), &[]), None);
        // An unusable scale costs only the scaling.
        assert_eq!(
            fitted(at([9000, 0, 1200, 800], 0), &[laptop()]),
            Some([1680, 0, 1200, 800])
        );
        // An unusable monitor is only a hint.
        let odd = WindowPlace {
            maximized_on: Some([i32::MIN, i32::MAX, i32::MAX, -1]),
            ..at([300, 200, 1200, 800], 168)
        };
        assert!(fit(&odd, true, &both).is_some());
    }
}
