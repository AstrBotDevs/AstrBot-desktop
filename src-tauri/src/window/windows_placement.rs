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

#[cfg(windows)]
pub(super) fn recover_offscreen_window(window: &tauri::WebviewWindow) -> Result<bool, String> {
    use tauri::{LogicalSize, Manager};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};

    // The caller has asked to unminimize. Never move an actually iconic HWND.
    if window.is_minimized().map_err(|error| error.to_string())? {
        return Ok(false);
    }
    let window_rect = WindowRect {
        position: window.outer_position().map_err(|error| error.to_string())?,
        size: window.outer_size().map_err(|error| error.to_string())?,
    };
    let monitors = window
        .available_monitors()
        .map_err(|error| error.to_string())?;
    let primary = window
        .primary_monitor()
        .map_err(|error| error.to_string())?;
    let Some(target) = primary.as_ref().or_else(|| monitors.first()) else {
        return Ok(false);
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
    let default_size =
        LogicalSize::new(config.width, config.height).to_physical(target.scale_factor());
    let Some(recovered) = recovery_rect(
        window_rect,
        monitors.iter().map(|monitor| *monitor.work_area()),
        *target.work_area(),
        default_size,
    ) else {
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
    if moved == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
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
}
