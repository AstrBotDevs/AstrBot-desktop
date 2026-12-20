use tauri::{PhysicalPosition, PhysicalRect, PhysicalSize};

type WindowRect = PhysicalRect<i32, u32>;

// Win32 parks minimized windows here. If this becomes the normal position,
// both the position and the size need to be restored.
const MINIMIZED_POSITION: PhysicalPosition<i32> = PhysicalPosition::new(-32000, -32000);

fn intersects(a: WindowRect, b: WindowRect) -> bool {
    fn overlaps(a: i32, a_len: u32, b: i32, b_len: u32) -> bool {
        let (a, b) = (i64::from(a), i64::from(b));
        a_len != 0 && b_len != 0 && a < b + i64::from(b_len) && b < a + i64::from(a_len)
    }
    overlaps(a.position.x, a.size.width, b.position.x, b.size.width)
        && overlaps(a.position.y, a.size.height, b.position.y, b.size.height)
}

fn recovery_rect(
    window: WindowRect,
    work_areas: impl IntoIterator<Item = WindowRect>,
    target: WindowRect,
    default_size: PhysicalSize<u32>,
) -> Option<WindowRect> {
    if intersects(window, target) || work_areas.into_iter().any(|area| intersects(window, area)) {
        return None;
    }

    let preferred_size = if window.position == MINIMIZED_POSITION {
        default_size
    } else {
        window.size
    };
    let size = PhysicalSize::new(
        preferred_size.width.min(target.size.width),
        preferred_size.height.min(target.size.height),
    );
    if size.width == 0 || size.height == 0 {
        return None;
    }
    Some(WindowRect {
        position: PhysicalPosition::new(
            target
                .position
                .x
                .saturating_add(((target.size.width - size.width) / 2) as i32),
            target
                .position
                .y
                .saturating_add(((target.size.height - size.height) / 2) as i32),
        ),
        size,
    })
}

fn with_recovery_fallback<T>(
    primary: Result<T, String>,
    fallback: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    primary.or_else(|error| {
        fallback().map_err(|fallback_error| format!("{error}. Fallback failed: {fallback_error}"))
    })
}

#[cfg(windows)]
fn win32_recovery_rect(
    window: WindowRect,
    default_size: PhysicalSize<u32>,
) -> Result<Option<WindowRect>, String> {
    use windows_sys::Win32::{
        Foundation::RECT,
        Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONULL,
            MONITOR_DEFAULTTOPRIMARY,
        },
    };

    let rect = RECT {
        left: window.position.x,
        top: window.position.y,
        right: window.position.x.saturating_add_unsigned(window.size.width),
        bottom: window
            .position
            .y
            .saturating_add_unsigned(window.size.height),
    };
    // SAFETY: rect is a valid screen rectangle in physical pixels. The
    // null-default flag distinguishes a missing display from a negative origin.
    if !unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) }.is_null() {
        return Ok(None);
    }
    // SAFETY: rect remains valid. The primary display is the fallback target
    // when no display intersects the window.
    let monitor = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTOPRIMARY) };
    if monitor.is_null() {
        return Err("Win32 could not find a recovery monitor".into());
    }
    let empty = RECT {
        left: 0,
        right: 0,
        top: 0,
        bottom: 0,
    };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        rcMonitor: empty,
        rcWork: empty,
        dwFlags: 0,
    };
    // SAFETY: monitor came from MonitorFromRect and info has the required size.
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return Err(format!(
            "GetMonitorInfoW failed ({})",
            std::io::Error::last_os_error()
        ));
    }
    let work = info.rcWork;
    if work.right <= work.left || work.bottom <= work.top {
        return Err("Win32 returned an empty recovery work area".into());
    }
    let target = WindowRect {
        position: PhysicalPosition::new(work.left, work.top),
        size: PhysicalSize::new(
            work.right.abs_diff(work.left),
            work.bottom.abs_diff(work.top),
        ),
    };
    Ok(recovery_rect(window, [], target, default_size))
}

#[cfg(windows)]
pub(super) fn recover_offscreen_window(window: &tauri::WebviewWindow) -> Result<bool, String> {
    use tauri::{LogicalSize, Manager};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MoveWindow, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
    };

    // The caller has asked to unminimize. Never move an actually iconic HWND.
    if window.is_minimized().map_err(|error| error.to_string())? {
        return Ok(false);
    }
    let window_rect = WindowRect {
        position: window.outer_position().map_err(|error| error.to_string())?,
        size: window.outer_size().map_err(|error| error.to_string())?,
    };
    let Some(config) = window
        .config()
        .app
        .windows
        .iter()
        .find(|config| config.label == window.label())
    else {
        return Err("missing main window configuration".into());
    };
    let logical_size = LogicalSize::new(config.width, config.height);
    let primary = window.primary_monitor().ok().flatten();
    let lookup = (|| {
        let monitors = window
            .available_monitors()
            .map_err(|error| format!("Could not enumerate Tauri monitors ({error})"))?;
        let first = monitors.first().ok_or("Tauri returned no monitors")?;
        let target = primary.as_ref().unwrap_or(first);
        if std::iter::once(target).chain(&monitors).any(|monitor| {
            let size = monitor.work_area().size;
            size.width == 0 || size.height == 0
        }) {
            return Err("Tauri returned an empty monitor work area".into());
        }
        Ok(recovery_rect(
            window_rect,
            monitors.iter().map(|monitor| *monitor.work_area()),
            *target.work_area(),
            logical_size.to_physical(target.scale_factor()),
        ))
    })();
    let Some(recovered) = with_recovery_fallback(lookup, || {
        let scale = primary
            .as_ref()
            .map(|monitor| monitor.scale_factor())
            .or_else(|| window.scale_factor().ok())
            .unwrap_or(1.0);
        win32_recovery_rect(window_rect, logical_size.to_physical(scale))
    })?
    else {
        return Ok(false);
    };

    let hwnd = window.hwnd().map_err(|error| error.to_string())?;
    // SAFETY: hwnd comes from the live Tauri window. All coordinates are screen
    // pixels. Apply position and outer dimensions together without showing it.
    let moved = unsafe {
        SetWindowPos(
            hwnd.0,
            std::ptr::null_mut(),
            recovered.position.x,
            recovered.position.y,
            recovered.size.width as i32,
            recovered.size.height as i32,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
    };
    let move_result = if moved == 0 {
        Err(format!(
            "SetWindowPos failed ({})",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    };
    with_recovery_fallback(move_result, || {
        // SAFETY: the same live HWND and outer screen rectangle are valid for
        // MoveWindow. Repaint if the off-screen window was already visible.
        let moved = unsafe {
            MoveWindow(
                hwnd.0,
                recovered.position.x,
                recovered.position.y,
                recovered.size.width as i32,
                recovered.size.height as i32,
                1,
            )
        };
        if moved == 0 {
            Err(format!(
                "MoveWindow failed ({})",
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(())
        }
    })?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMARY: WindowRect = rect(0, 40, 2560, 1400);
    const DEFAULT: PhysicalSize<u32> = PhysicalSize::new(1920, 1200);

    const fn rect(x: i32, y: i32, width: u32, height: u32) -> WindowRect {
        WindowRect {
            position: PhysicalPosition::new(x, y),
            size: PhysicalSize::new(width, height),
        }
    }

    #[test]
    fn replaces_the_minimize_rect_with_the_configured_size() {
        let recovered = recovery_rect(rect(-32000, -32000, 237, 39), [], PRIMARY, DEFAULT).unwrap();
        assert_eq!(recovered.position, PhysicalPosition::new(320, 140));
        assert_eq!(recovered.size, DEFAULT);
    }

    #[test]
    fn leaves_windows_on_a_secondary_monitor_at_negative_coordinates() {
        let secondary = rect(-1920, 0, 1920, 1040);
        let window = rect(-1700, 100, 1280, 800);
        assert!(recovery_rect(window, [secondary], PRIMARY, DEFAULT).is_none());
    }

    #[test]
    fn leaves_partially_visible_windows_in_place() {
        assert!(recovery_rect(rect(-100, 200, 400, 800), [], PRIMARY, DEFAULT).is_none());
    }

    #[test]
    fn repositions_an_offscreen_window_and_caps_it_to_the_work_area() {
        let recovered = recovery_rect(rect(3000, 0, 900, 2000), [], PRIMARY, DEFAULT).unwrap();
        assert_eq!(recovered.position, PhysicalPosition::new(830, 40));
        assert_eq!(recovered.size, PhysicalSize::new(900, 1400));
    }

    #[test]
    fn successful_lookup_leaves_a_valid_window_in_place_without_fallback() {
        let result = with_recovery_fallback(Ok(None::<WindowRect>), || {
            panic!("an on-screen window needs no fallback")
        });
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn failed_lookup_uses_the_fallback_placement() {
        let result = with_recovery_fallback(Err("no Tauri monitors".into()), || {
            Ok(recovery_rect(
                rect(-32000, -32000, 237, 39),
                [],
                PRIMARY,
                DEFAULT,
            ))
        });
        assert_eq!(result.unwrap().unwrap().size, DEFAULT);
    }

    #[test]
    fn failed_recovery_reports_both_attempts() {
        let result = with_recovery_fallback(Err("SetWindowPos failed".into()), || {
            Err::<(), _>("MoveWindow failed".into())
        });
        let error = result.unwrap_err();
        assert!(error.contains("SetWindowPos failed"));
        assert!(error.contains("MoveWindow failed"));
    }
}
