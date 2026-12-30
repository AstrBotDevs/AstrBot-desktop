use tauri::{AppHandle, Manager, WebviewWindow};

use crate::{
    append_desktop_log, desktop_settings::CloseAction, lifecycle, tray, window::main_window,
    DEFAULT_SHELL_LOCALE,
};

pub(crate) fn apply_close_action(app_handle: &AppHandle, choice: CloseAction) {
    match choice {
        CloseAction::HideToTray => {
            hide_main_window(app_handle, DEFAULT_SHELL_LOCALE, append_desktop_log);
        }
        CloseAction::Exit => lifecycle::events::handle_tray_quit(app_handle),
    }
}

fn tray_visibility_override(requested: bool) -> Option<bool> {
    // On Windows, read the resulting state so a failed show or hide leaves the
    // menu in sync. Keep the requested label on platforms where the visibility
    // change can be applied asynchronously.
    (!cfg!(windows)).then_some(requested)
}

pub fn show_main_window<F>(app_handle: &AppHandle, default_shell_locale: &'static str, log: F)
where
    F: Fn(&str),
{
    main_window::show_main_window(app_handle, &log);
    tray::labels::update_tray_menu_labels_with_visibility(
        app_handle,
        default_shell_locale,
        tray_visibility_override(true),
        log,
    );
}

pub fn hide_main_window<F>(app_handle: &AppHandle, default_shell_locale: &'static str, log: F)
where
    F: Fn(&str),
{
    main_window::hide_main_window(app_handle, &log);
    tray::labels::update_tray_menu_labels_with_visibility(
        app_handle,
        default_shell_locale,
        tray_visibility_override(false),
        log,
    );
}

fn should_hide_on_toggle(
    visible: bool,
    is_windows: bool,
    is_minimized: impl FnOnce() -> tauri::Result<bool>,
) -> tauri::Result<bool> {
    // A minimized Windows window still reports visible via IsWindowVisible.
    Ok(visible && !(is_windows && is_minimized()?))
}

pub(crate) fn should_hide_main_window(window: &WebviewWindow) -> tauri::Result<bool> {
    should_hide_on_toggle(window.is_visible()?, cfg!(windows), || {
        window.is_minimized()
    })
}

pub fn toggle_main_window<F>(app_handle: &AppHandle, default_shell_locale: &'static str, log: F)
where
    F: Fn(&str) + Copy,
{
    let Some(window) = app_handle.get_webview_window("main") else {
        log("toggle_main_window skipped: main window not found");
        return;
    };

    match should_hide_main_window(&window) {
        Ok(true) => hide_main_window(app_handle, default_shell_locale, log),
        Ok(false) => show_main_window(app_handle, default_shell_locale, log),
        Err(error) => log(&format!(
            "failed to read main window state in toggle_main_window: {error}"
        )),
    }
}

pub fn reload_main_window<F>(app_handle: &AppHandle, log: F)
where
    F: Fn(&str),
{
    main_window::reload_main_window(app_handle, log);
}

#[cfg(test)]
mod tests {
    use super::should_hide_on_toggle;

    #[test]
    fn windows_tray_toggle_shows_hidden_or_minimized_windows() {
        assert!(!should_hide_on_toggle(true, true, || Ok(true)).unwrap());
        assert!(!should_hide_on_toggle(false, true, || panic!("window is hidden")).unwrap());
        assert!(should_hide_on_toggle(true, true, || Ok(false)).unwrap());
    }

    #[test]
    fn non_windows_tray_toggle_uses_visibility_only() {
        let read_minimized = || panic!("only Windows needs the minimization state");
        assert!(should_hide_on_toggle(true, false, read_minimized).unwrap());
        assert!(!should_hide_on_toggle(false, false, read_minimized).unwrap());
    }
}
