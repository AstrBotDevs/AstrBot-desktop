use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager,
};
use tauri_plugin_autostart::ManagerExt;

use crate::{
    append_desktop_log, runtime_paths, shell_locale,
    tray::{actions, labels, menu_handler},
    window, TrayMenuState, DEFAULT_SHELL_LOCALE, TRAY_ID,
};

#[cfg(windows)]
fn sync_toggle_label_on_minimize(app_handle: &AppHandle) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tauri::WindowEvent;

    let Some(window) = app_handle.get_webview_window("main") else {
        return;
    };
    let was_minimized = AtomicBool::new(window.is_minimized().unwrap_or(false));
    let main_window = window.clone();
    let app_handle = app_handle.clone();
    window.on_window_event(move |event| {
        // The Windows tray menu can open before Tauri dispatches the tray click.
        // Refresh the menu as soon as the window enters or leaves minimization.
        if !matches!(event, WindowEvent::Resized(_)) {
            return;
        }
        let Ok(minimized) = main_window.is_minimized() else {
            return;
        };
        if was_minimized.swap(minimized, Ordering::Relaxed) != minimized {
            labels::update_tray_menu_labels(&app_handle, DEFAULT_SHELL_LOCALE, append_desktop_log);
        }
    });
}

pub fn setup_tray(app_handle: &AppHandle) -> Result<(), String> {
    let locale = shell_locale::resolve_shell_locale(
        DEFAULT_SHELL_LOCALE,
        runtime_paths::default_packaged_root_dir(),
    );
    let shell_texts = shell_locale::shell_texts_for_locale(locale);
    let desktop_settings = app_handle.state::<crate::DesktopSettingsCache>().get();
    let launch_at_login_checked = app_handle
        .autolaunch()
        .is_enabled()
        .unwrap_or(desktop_settings.launch_at_login);
    let hide_on_toggle = app_handle
        .get_webview_window("main")
        .and_then(|window| window::actions::should_hide_main_window(&window).ok())
        .unwrap_or(true);
    let toggle_label = if hide_on_toggle {
        shell_texts.tray_hide
    } else {
        shell_texts.tray_show
    };

    let toggle_item = MenuItem::with_id(
        app_handle,
        actions::TRAY_MENU_TOGGLE_WINDOW,
        toggle_label,
        true,
        None::<&str>,
    )
    .map_err(|error| format!("Failed to create tray toggle menu item: {error}"))?;
    let reload_item = MenuItem::with_id(
        app_handle,
        actions::TRAY_MENU_RELOAD_WINDOW,
        shell_texts.tray_reload,
        true,
        None::<&str>,
    )
    .map_err(|error| format!("Failed to create tray reload menu item: {error}"))?;
    let restart_backend_item = MenuItem::with_id(
        app_handle,
        actions::TRAY_MENU_RESTART_BACKEND,
        shell_texts.tray_restart_backend,
        true,
        None::<&str>,
    )
    .map_err(|error| format!("Failed to create tray restart menu item: {error}"))?;
    let launch_at_login_item = CheckMenuItem::with_id(
        app_handle,
        actions::TRAY_MENU_LAUNCH_AT_LOGIN,
        shell_texts.tray_launch_at_login,
        true,
        launch_at_login_checked,
        None::<&str>,
    )
    .map_err(|error| format!("Failed to create tray launch at login menu item: {error}"))?;
    let silent_launch_item = CheckMenuItem::with_id(
        app_handle,
        actions::TRAY_MENU_SILENT_LAUNCH,
        shell_texts.tray_silent_launch,
        true,
        desktop_settings.silent_launch,
        None::<&str>,
    )
    .map_err(|error| format!("Failed to create tray silent launch menu item: {error}"))?;
    #[cfg(windows)]
    let close_behavior_item = MenuItem::with_id(
        app_handle,
        actions::TRAY_MENU_CLOSE_TO_TRAY,
        shell_texts.tray_close_behavior,
        true,
        None::<&str>,
    )
    .map_err(|error| format!("Failed to create tray reset close choice menu item: {error}"))?;
    #[cfg(not(windows))]
    let close_behavior_item = CheckMenuItem::with_id(
        app_handle,
        actions::TRAY_MENU_CLOSE_TO_TRAY,
        shell_texts.tray_close_behavior,
        true,
        desktop_settings.close_to_tray,
        None::<&str>,
    )
    .map_err(|error| format!("Failed to create tray close to tray menu item: {error}"))?;
    let plugin_ui_extensions_item = CheckMenuItem::with_id(
        app_handle,
        actions::TRAY_MENU_PLUGIN_UI_EXTENSIONS,
        shell_texts.tray_plugin_ui_extensions,
        true,
        desktop_settings.plugin_ui_extensions_enabled,
        None::<&str>,
    )
    .map_err(|error| format!("Failed to create tray plugin UI extensions menu item: {error}"))?;
    let clear_plugin_ui_extension_grants_item = MenuItem::with_id(
        app_handle,
        actions::TRAY_MENU_CLEAR_PLUGIN_UI_EXTENSION_GRANTS,
        shell_texts.tray_clear_plugin_ui_extension_grants,
        true,
        None::<&str>,
    )
    .map_err(|error| format!("Failed to create tray clear plugin UI grants menu item: {error}"))?;
    let quit_item = MenuItem::with_id(
        app_handle,
        actions::TRAY_MENU_QUIT,
        shell_texts.tray_quit,
        true,
        None::<&str>,
    )
    .map_err(|error| format!("Failed to create tray quit menu item: {error}"))?;
    let separator = PredefinedMenuItem::separator(app_handle)
        .map_err(|error| format!("Failed to create tray separator menu item: {error}"))?;
    let settings_separator = PredefinedMenuItem::separator(app_handle)
        .map_err(|error| format!("Failed to create tray settings separator menu item: {error}"))?;

    let menu = Menu::with_items(
        app_handle,
        &[
            &toggle_item,
            &reload_item,
            &restart_backend_item,
            &settings_separator,
            &launch_at_login_item,
            &silent_launch_item,
            &close_behavior_item,
            &plugin_ui_extensions_item,
            &clear_plugin_ui_extension_grants_item,
            &separator,
            &quit_item,
        ],
    )
    .map_err(|error| format!("Failed to build tray menu: {error}"))?;

    if !app_handle.manage(TrayMenuState {
        toggle_item: toggle_item.clone(),
        reload_item: reload_item.clone(),
        restart_backend_item: restart_backend_item.clone(),
        launch_at_login_item: launch_at_login_item.clone(),
        silent_launch_item: silent_launch_item.clone(),
        close_behavior_item: close_behavior_item.clone(),
        plugin_ui_extensions_item: plugin_ui_extensions_item.clone(),
        clear_plugin_ui_extension_grants_item: clear_plugin_ui_extension_grants_item.clone(),
        quit_item: quit_item.clone(),
    }) {
        append_desktop_log("tray menu state already exists, skipping manage");
    }

    let tray_builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("AstrBot")
        .icon(tauri::include_image!("./icons/tray.png"))
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| menu_handler::handle_tray_menu_event(app, event.id().as_ref()))
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                labels::update_tray_menu_labels(
                    tray.app_handle(),
                    DEFAULT_SHELL_LOCALE,
                    append_desktop_log,
                );
                if button == MouseButton::Left {
                    window::actions::toggle_main_window(
                        tray.app_handle(),
                        DEFAULT_SHELL_LOCALE,
                        append_desktop_log,
                    );
                }
            }
        });

    #[cfg(target_os = "macos")]
    let tray_builder = tray_builder.icon_as_template(true);

    tray_builder
        .build(app_handle)
        .map_err(|error| format!("Failed to create tray icon: {error}"))?;

    #[cfg(windows)]
    sync_toggle_label_on_minimize(app_handle);

    labels::update_tray_menu_labels(app_handle, DEFAULT_SHELL_LOCALE, append_desktop_log);
    Ok(())
}
