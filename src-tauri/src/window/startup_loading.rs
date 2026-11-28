use std::env;

use tauri::{utils::config::WindowConfig, webview::Color, AppHandle, Manager, Theme, WebviewUrl};
use url::Url;

use crate::{desktop_settings::StartupTheme, startup_mode, BackendState};

pub(crate) fn configure_startup_theme(config: &mut WindowConfig, theme: StartupTheme) {
    let (fragment, native_theme) = match theme {
        StartupTheme::Light => ("#startup-theme=light", Theme::Light),
        StartupTheme::Dark => ("#startup-theme=dark", Theme::Dark),
        StartupTheme::System => return,
    };
    // Tauri resolves this fragment against its app base URL, including devUrl in dev builds.
    config.url = WebviewUrl::App(fragment.into());
    config.background_color = Some(startup_background(native_theme));
}

fn startup_background(theme: Theme) -> Color {
    if theme == Theme::Dark {
        Color(26, 26, 26, 255)
    } else {
        Color(244, 247, 251, 255)
    }
}

pub(crate) fn apply_system_startup_background(app: &AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window("main") {
        // Set both background layers while the startup window is still hidden.
        window.set_background_color(Some(startup_background(window.theme()?)))?;
    }
    Ok(())
}

pub fn should_apply_startup_loading_mode(webview_label: &str, page_url: &Url) -> bool {
    if webview_label != "main" {
        return false;
    }

    if !(matches!(page_url.scheme(), "tauri" | "file")
        || (matches!(page_url.scheme(), "http" | "https")
            && page_url.host_str() == Some("tauri.localhost")))
    {
        return false;
    }

    let path = page_url.path();
    path == "/" || path == "/index.html"
}

pub fn apply_startup_loading_mode<F>(
    app_handle: &AppHandle,
    webview: &tauri::Webview<tauri::Wry>,
    startup_mode_env: &str,
    log: F,
) where
    F: Fn(&str) + Copy,
{
    let mode = resolve_startup_loading_mode(app_handle, startup_mode_env, log);
    let mode_js = serde_json::to_string(mode).expect("serializing startup mode");
    let script = format!(
        "if (typeof window !== 'undefined' && typeof window.__astrbotSetStartupMode === 'function') {{ window.__astrbotSetStartupMode({mode_js}); }}"
    );
    if let Err(error) = webview.eval(&script) {
        log(&format!("failed to apply startup loading mode: {error}"));
    }
}

fn resolve_startup_loading_mode<F>(
    app_handle: &AppHandle,
    startup_mode_env: &str,
    log: F,
) -> &'static str
where
    F: Fn(&str) + Copy,
{
    let state = app_handle.state::<BackendState>();
    match state.startup_loading_mode.lock() {
        Ok(guard) => {
            if let Some(mode) = *guard {
                return mode;
            }
        }
        Err(error) => {
            log(&format!(
                "startup loading mode cache lock poisoned (read), recomputing mode: {error}"
            ));
        }
    }

    let mode = resolve_startup_loading_mode_uncached(&state, app_handle, startup_mode_env, log);
    match state.startup_loading_mode.lock() {
        Ok(mut guard) => {
            *guard = Some(mode);
        }
        Err(error) => {
            log(&format!(
                "startup loading mode cache lock poisoned (write), skip cache update: {error}"
            ));
        }
    }
    mode
}

fn resolve_startup_loading_mode_uncached<F>(
    state: &BackendState,
    app_handle: &AppHandle,
    startup_mode_env: &str,
    log: F,
) -> &'static str
where
    F: Fn(&str) + Copy,
{
    if let Ok(raw_mode) = env::var(startup_mode_env) {
        let (mode, message) = startup_mode::resolve_mode_from_env(&raw_mode, startup_mode_env);
        if let Some(message) = message {
            log(&message);
        }
        return mode.as_str();
    }

    match state.resolve_launch_plan(app_handle) {
        Ok(plan) => {
            let (mode, message) =
                startup_mode::resolve_mode_from_webui_dir(plan.webui_dir.as_deref());
            if let Some(message) = message {
                log(&message);
            }
            mode.as_str()
        }
        Err(error) => {
            log(&format!(
                "failed to resolve startup mode from launch plan, fallback to loading: {error}"
            ));
            startup_mode::STARTUP_MODE_LOADING
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_background_matches_native_dark_and_light_themes() {
        assert_eq!(
            startup_background(tauri::Theme::Dark),
            Color(26, 26, 26, 255)
        );
        assert_eq!(
            startup_background(tauri::Theme::Light),
            Color(244, 247, 251, 255)
        );
    }

    #[test]
    fn should_apply_startup_loading_mode_requires_main_window_and_local_index() {
        let file_index = Url::parse("file:///index.html").expect("parse file url");
        assert!(should_apply_startup_loading_mode("main", &file_index));

        let http_index = Url::parse("http://127.0.0.1:6185/").expect("parse http url");
        assert!(!should_apply_startup_loading_mode("main", &http_index));
        assert!(!should_apply_startup_loading_mode("other", &file_index));
    }
}
