use std::{fs, io::Write, path::Path, sync::Mutex};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

#[derive(Debug)]
pub(crate) struct DesktopSettingsCache {
    settings: Mutex<DesktopSettings>,
}

impl DesktopSettingsCache {
    pub(crate) fn new(settings: DesktopSettings) -> Self {
        Self {
            settings: Mutex::new(settings),
        }
    }

    pub(crate) fn get(&self) -> DesktopSettings {
        self.settings
            .lock()
            .expect("desktop settings cache lock")
            .clone()
    }

    pub(crate) fn update(
        &self,
        persist: impl FnOnce(&DesktopSettings) -> Result<DesktopSettings, String>,
    ) -> Result<(), String> {
        let mut settings = self.settings.lock().expect("desktop settings cache lock");
        *settings = persist(&settings)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DesktopSettingKey {
    LaunchAtLogin,
    SilentLaunch,
    #[cfg(any(not(windows), test))]
    CloseToTray,
    PluginUiExtensions,
}

const STARTUP_THEME_FIELD: &str = "startupTheme";
const LAUNCH_PREFERENCES_FIELD: &str = "launchPreferences";

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DesktopHome {
    Chat,
    #[default]
    Bot,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct LaunchPreferences {
    pub(crate) home: DesktopHome,
    pub(crate) onboarding_completed: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum StartupTheme {
    Light,
    Dark,
    #[default]
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CloseAction {
    HideToTray,
    Exit,
}

fn deserialize_windows_close_action<'de, D>(
    deserializer: D,
) -> Result<Option<CloseAction>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).ok())
}

fn default_launch_at_login() -> bool {
    false
}

fn default_silent_launch() -> bool {
    false
}

fn default_close_to_tray() -> bool {
    true
}

fn default_plugin_ui_extensions_enabled() -> bool {
    true
}

fn deserialize_plugin_ui_extension_grants<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::Array(grants) => grants
            .into_iter()
            .filter_map(|grant| grant.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct DesktopSettings {
    #[serde(rename = "launchAtLogin", default = "default_launch_at_login")]
    pub(crate) launch_at_login: bool,
    #[serde(rename = "silentLaunch", default = "default_silent_launch")]
    pub(crate) silent_launch: bool,
    #[serde(rename = "closeToTray", default = "default_close_to_tray")]
    pub(crate) close_to_tray: bool,
    #[serde(
        rename = "windowsCloseAction",
        default,
        deserialize_with = "deserialize_windows_close_action",
        skip_serializing_if = "Option::is_none"
    )]
    windows_close_action: Option<CloseAction>,
    #[serde(
        rename = "pluginUiExtensionsEnabled",
        default = "default_plugin_ui_extensions_enabled"
    )]
    pub(crate) plugin_ui_extensions_enabled: bool,
    #[serde(
        rename = "pluginUiExtensionGrants",
        default,
        deserialize_with = "deserialize_plugin_ui_extension_grants"
    )]
    pub(crate) plugin_ui_extension_grants: Vec<String>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            launch_at_login: default_launch_at_login(),
            silent_launch: default_silent_launch(),
            close_to_tray: default_close_to_tray(),
            windows_close_action: None,
            plugin_ui_extensions_enabled: default_plugin_ui_extensions_enabled(),
            plugin_ui_extension_grants: Vec::new(),
            other: Map::new(),
        }
    }
}

impl DesktopSettings {
    pub(crate) fn launch_preferences(&self) -> LaunchPreferences {
        self.other
            .get(LAUNCH_PREFERENCES_FIELD)
            .and_then(|value| LaunchPreferences::deserialize(value).ok())
            .unwrap_or_default()
    }

    pub(crate) fn startup_theme(&self) -> StartupTheme {
        self.other
            .get(STARTUP_THEME_FIELD)
            .and_then(|value| StartupTheme::deserialize(value).ok())
            .unwrap_or_default()
    }

    pub(crate) fn close_action(&self, is_windows: bool) -> Option<CloseAction> {
        if is_windows {
            self.windows_close_action
        } else if self.close_to_tray {
            Some(CloseAction::HideToTray)
        } else {
            Some(CloseAction::Exit)
        }
    }

    fn set(&mut self, key: DesktopSettingKey, value: bool) {
        match key {
            DesktopSettingKey::LaunchAtLogin => self.launch_at_login = value,
            DesktopSettingKey::SilentLaunch => self.silent_launch = value,
            #[cfg(any(not(windows), test))]
            DesktopSettingKey::CloseToTray => self.close_to_tray = value,
            DesktopSettingKey::PluginUiExtensions => self.plugin_ui_extensions_enabled = value,
        }
    }
}

fn load_state(path: &Path) -> Result<DesktopSettings, String> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DesktopSettings::default());
        }
        Err(error) => {
            return Err(format!(
                "Failed to read desktop settings state {}: {}",
                path.display(),
                error
            ));
        }
    };

    match serde_json::from_str::<DesktopSettings>(&raw) {
        Ok(state) => Ok(state),
        Err(error) => {
            crate::append_desktop_log(&format!(
                "failed to parse desktop settings state {}: {}. resetting state file",
                path.display(),
                error
            ));
            let default_state = DesktopSettings::default();
            if let Err(save_error) = save_state(path, &default_state) {
                crate::append_desktop_log(&format!(
                    "failed to persist reset desktop settings state {}: {}",
                    path.display(),
                    save_error
                ));
            }
            Ok(default_state)
        }
    }
}

fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    if let Some(parent_dir) = path.parent() {
        fs::create_dir_all(parent_dir).map_err(|error| {
            format!(
                "Failed to create desktop settings directory {}: {}",
                parent_dir.display(),
                error
            )
        })?;
    }

    Ok(())
}

fn save_state(path: &Path, state: &DesktopSettings) -> Result<(), String> {
    ensure_parent_dir(path)?;

    let serialized = serde_json::to_string_pretty(state)
        .map_err(|error| format!("Failed to serialize desktop settings state: {error}"))?;
    let tmp_name = format!(
        "{}.tmp",
        path.file_name()
            .map(|value| value.to_string_lossy())
            .unwrap_or_default()
    );
    let tmp_path = path.with_file_name(tmp_name);

    let mut file = fs::File::create(&tmp_path).map_err(|error| {
        format!(
            "Failed to create temporary desktop settings state file {}: {}",
            tmp_path.display(),
            error
        )
    })?;
    file.write_all(serialized.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|error| {
            format!(
                "Failed to write temporary desktop settings state file {}: {}",
                tmp_path.display(),
                error
            )
        })?;
    fs::rename(&tmp_path, path).map_err(|error| {
        format!(
            "Failed to atomically replace desktop settings state file {}: {}",
            path.display(),
            error
        )
    })
}

pub(crate) fn read_desktop_settings(packaged_root_dir: Option<&Path>) -> DesktopSettings {
    let _state_guard = crate::desktop_state::lock_desktop_state();
    let Some(state_path) = crate::desktop_state::resolve_desktop_state_path(packaged_root_dir)
    else {
        return DesktopSettings::default();
    };

    match load_state(&state_path) {
        Ok(state) => state,
        Err(error) => {
            crate::append_desktop_log(&error);
            DesktopSettings::default()
        }
    }
}

pub(crate) fn write_desktop_setting(
    packaged_root_dir: Option<&Path>,
    key: DesktopSettingKey,
    value: bool,
) -> Result<DesktopSettings, String> {
    update_desktop_settings(packaged_root_dir, |state| state.set(key, value))
}

#[cfg(any(windows, test))]
pub(crate) fn write_windows_close_action(
    packaged_root_dir: Option<&Path>,
    action: Option<CloseAction>,
) -> Result<DesktopSettings, String> {
    update_desktop_settings(packaged_root_dir, |state| {
        state.windows_close_action = action
    })
}

fn update_desktop_settings(
    packaged_root_dir: Option<&Path>,
    update: impl FnOnce(&mut DesktopSettings),
) -> Result<DesktopSettings, String> {
    let _state_guard = crate::desktop_state::lock_desktop_state();
    let Some(state_path) = crate::desktop_state::resolve_desktop_state_path(packaged_root_dir)
    else {
        let message =
            "Desktop settings state path is unavailable; cannot persist setting.".to_string();
        crate::append_desktop_log(&message);
        return Err(message);
    };

    let mut state = load_state(&state_path)?;
    update(&mut state);
    save_state(&state_path, &state)?;
    Ok(state)
}

pub(crate) fn grant_plugin_ui_extension(
    packaged_root_dir: Option<&Path>,
    plugin: &str,
) -> Result<DesktopSettings, String> {
    let _state_guard = crate::desktop_state::lock_desktop_state();
    let Some(state_path) = crate::desktop_state::resolve_desktop_state_path(packaged_root_dir)
    else {
        let message =
            "Desktop settings state path is unavailable; cannot persist plugin UI extension grant."
                .to_string();
        crate::append_desktop_log(&message);
        return Err(message);
    };

    let mut state = load_state(&state_path)?;
    state.plugin_ui_extension_grants.push(plugin.to_string());
    state.plugin_ui_extension_grants.sort();
    state.plugin_ui_extension_grants.dedup();
    save_state(&state_path, &state)?;
    Ok(state)
}

pub(crate) fn write_launch_preferences(
    packaged_root_dir: Option<&Path>,
    home: DesktopHome,
    complete_onboarding: bool,
) -> Result<DesktopSettings, String> {
    update_desktop_settings(packaged_root_dir, |state| {
        let preferences = LaunchPreferences {
            home,
            onboarding_completed: complete_onboarding
                || state.launch_preferences().onboarding_completed,
        };
        state.other.insert(
            LAUNCH_PREFERENCES_FIELD.into(),
            serde_json::to_value(preferences).expect("serialize launch preferences"),
        );
    })
}

pub(crate) fn write_startup_theme(
    packaged_root_dir: Option<&Path>,
    theme: StartupTheme,
) -> Result<DesktopSettings, String> {
    let _state_guard = crate::desktop_state::lock_desktop_state();
    let state_path = crate::desktop_state::resolve_desktop_state_path(packaged_root_dir)
        .ok_or_else(|| "Desktop settings state path is unavailable".to_string())?;
    let mut state = load_state(&state_path)?;
    if state.startup_theme() != theme {
        state
            .other
            .insert(STARTUP_THEME_FIELD.to_string(), serde_json::json!(theme));
        save_state(&state_path, &state)?;
    }
    Ok(state)
}

pub(crate) fn clear_plugin_ui_extension_grants(
    packaged_root_dir: Option<&Path>,
) -> Result<DesktopSettings, String> {
    let _state_guard = crate::desktop_state::lock_desktop_state();
    let Some(state_path) = crate::desktop_state::resolve_desktop_state_path(packaged_root_dir)
    else {
        let message =
            "Desktop settings state path is unavailable; cannot clear plugin UI extension grants."
                .to_string();
        crate::append_desktop_log(&message);
        return Err(message);
    };

    let mut state = load_state(&state_path)?;
    state.plugin_ui_extension_grants.clear();
    save_state(&state_path, &state)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    fn create_temp_case_dir(name: &str) -> PathBuf {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "astrbot-desktop-settings-test-{}-{}-{}",
            std::process::id(),
            name,
            ts
        ))
    }

    fn state_path(root: &std::path::Path) -> PathBuf {
        root.join("data").join("desktop_state.json")
    }

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<String>,
        _root_guard: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvVarGuard {
        fn clear(key: &'static str) -> Self {
            let guard = crate::desktop_state::ROOT_ENV_TEST_LOCK.lock().unwrap();
            let previous = std::env::var(key).ok();
            std::env::remove_var(key);
            Self {
                key,
                previous,
                _root_guard: guard,
            }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn settings(
        launch_at_login: bool,
        silent_launch: bool,
        close_to_tray: bool,
    ) -> DesktopSettings {
        DesktopSettings {
            launch_at_login,
            silent_launch,
            close_to_tray,
            ..DesktopSettings::default()
        }
    }

    #[test]
    fn desktop_settings_default_preserves_existing_close_to_tray_behavior() {
        assert_eq!(DesktopSettings::default(), settings(false, false, true));
    }

    #[test]
    fn changing_home_after_onboarding_preserves_completion() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().unwrap();
        let root = Some(root.path());
        assert_eq!(
            read_desktop_settings(root).launch_preferences(),
            LaunchPreferences::default()
        );
        write_launch_preferences(root, DesktopHome::Chat, true).unwrap();
        assert_eq!(
            read_desktop_settings(root).launch_preferences().home,
            DesktopHome::Chat
        );
        write_launch_preferences(root, DesktopHome::Bot, false).unwrap();
        assert_eq!(
            read_desktop_settings(root).launch_preferences(),
            LaunchPreferences {
                home: DesktopHome::Bot,
                onboarding_completed: true,
            }
        );
    }

    #[test]
    fn startup_theme_survives_reload_and_keeps_other_desktop_settings() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().expect("temp root");
        let path = state_path(root.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"silentLaunch":true,"startupTheme":17,"locale":"en-US"}"#,
        )
        .unwrap();

        let original = read_desktop_settings(Some(root.path()));
        assert_eq!(original.startup_theme(), StartupTheme::System);
        assert!(original.silent_launch);
        for theme in [
            StartupTheme::Dark,
            StartupTheme::Light,
            StartupTheme::System,
        ] {
            write_startup_theme(Some(root.path()), theme).expect("write startup theme");
            let reloaded = read_desktop_settings(Some(root.path()));
            assert_eq!(reloaded.startup_theme(), theme);
            assert!(reloaded.silent_launch);
            assert_eq!(
                reloaded.other.get("locale").and_then(Value::as_str),
                Some("en-US")
            );
        }
    }

    #[test]
    fn windows_close_choice_can_be_remembered_and_reset_without_changing_legacy_settings() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().unwrap();
        let path = state_path(root.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"closeToTray":false,"locale":"en-US"}"#).unwrap();

        let read = || read_desktop_settings(Some(root.path()));
        assert_eq!(read().close_action(true), None);
        assert_eq!(read().close_action(false), Some(CloseAction::Exit));

        for action in [Some(CloseAction::HideToTray), Some(CloseAction::Exit), None] {
            write_windows_close_action(Some(root.path()), action).unwrap();
            let saved = read();
            assert_eq!(saved.close_action(true), action);
            assert_eq!(saved.close_action(false), Some(CloseAction::Exit));
            assert_eq!(saved.other["locale"], "en-US");
        }
    }

    #[test]
    fn invalid_windows_close_choice_prompts_without_resetting_other_settings() {
        let settings: DesktopSettings =
            serde_json::from_str(r#"{"windowsCloseAction":"unknown","silentLaunch":true}"#)
                .unwrap();
        assert_eq!(settings.close_action(true), None);
        assert!(settings.silent_launch);
    }

    #[test]
    fn read_desktop_settings_maps_camel_case_fields() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = create_temp_case_dir("read");
        let path = state_path(&root);
        fs::create_dir_all(path.parent().expect("state parent")).expect("create state parent");
        fs::write(
            &path,
            r#"{"launchAtLogin":true,"silentLaunch":true,"closeToTray":false}"#,
        )
        .expect("write state");

        assert_eq!(
            read_desktop_settings(Some(&root)),
            settings(true, true, false)
        );
    }

    #[test]
    fn read_desktop_settings_applies_field_defaults_for_missing_values() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = create_temp_case_dir("defaults");
        let path = state_path(&root);
        fs::create_dir_all(path.parent().expect("state parent")).expect("create state parent");
        fs::write(&path, r#"{"silentLaunch":true}"#).expect("write state");

        assert_eq!(
            read_desktop_settings(Some(&root)),
            settings(false, true, true)
        );
    }

    #[test]
    fn malformed_plugin_grants_do_not_reset_other_desktop_state() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().expect("temp root");
        let path = state_path(root.path());
        fs::create_dir_all(path.parent().expect("state parent")).expect("create state parent");
        for (grants, normalized) in [
            (serde_json::json!(null), serde_json::json!([])),
            (serde_json::json!(false), serde_json::json!([])),
            (serde_json::json!(42), serde_json::json!([])),
            (serde_json::json!(1.5), serde_json::json!([])),
            (serde_json::json!("palette"), serde_json::json!([])),
            (serde_json::json!({"palette": true}), serde_json::json!([])),
            (serde_json::json!([]), serde_json::json!([])),
            (
                serde_json::json!([null, false, 42, {}, []]),
                serde_json::json!([]),
            ),
            (
                serde_json::json!(["palette", null, 42, false, {}, [], "other"]),
                serde_json::json!(["palette", "other"]),
            ),
            (
                serde_json::json!(["zeta", "palette", "palette"]),
                serde_json::json!(["zeta", "palette", "palette"]),
            ),
        ] {
            let mut expected = serde_json::json!({
                "launchAtLogin": true,
                "silentLaunch": false,
                "closeToTray": false,
                "pluginUiExtensionsEnabled": false,
                "pluginUiExtensionGrants": grants,
                "locale": "en-US",
                "updateChannel": "nightly",
                "unknown": {"preserve": [1, true, "value"]}
            });
            let original = serde_json::to_vec(&expected).unwrap();
            fs::write(&path, &original).expect("write state");

            let recovered = read_desktop_settings(Some(root.path()));
            assert!(recovered.launch_at_login);
            assert!(!recovered.close_to_tray);
            assert!(!recovered.plugin_ui_extensions_enabled);
            assert_eq!(
                serde_json::to_value(&recovered.plugin_ui_extension_grants).unwrap(),
                normalized
            );
            assert_eq!(recovered.other["unknown"], expected["unknown"]);
            assert_eq!(fs::read(&path).unwrap(), original);

            write_desktop_setting(Some(root.path()), DesktopSettingKey::SilentLaunch, true)
                .unwrap();
            expected["silentLaunch"] = serde_json::json!(true);
            expected["pluginUiExtensionGrants"] = normalized;
            let persisted: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(persisted, expected);
        }
    }

    #[test]
    fn desktop_settings_cache_returns_updated_value_without_reloading_file() {
        let cache = DesktopSettingsCache::new(DesktopSettings::default());
        let updated = settings(true, true, false);

        cache.update(|_| Ok(updated.clone())).expect("update cache");

        assert_eq!(cache.get(), updated);
    }

    #[test]
    fn cache_keeps_previous_settings_when_persistence_fails() {
        let previous = settings(true, false, false);
        let cache = DesktopSettingsCache::new(previous.clone());
        assert_eq!(
            cache.update(|_| Err("write failed".to_string())),
            Err("write failed".to_string())
        );
        assert_eq!(cache.get(), previous);
    }

    #[test]
    fn concurrent_cache_updates_publish_in_persistence_order() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().unwrap();
        let cache = DesktopSettingsCache::new(DesktopSettings::default());
        let (persisted_tx, persisted_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let cache_ref = &cache;
            let root_path = root.path();
            let first = scope.spawn(move || {
                cache_ref.update(|_| {
                    let updated = grant_plugin_ui_extension(Some(root_path), "palette")?;
                    persisted_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(updated)
                })
            });
            persisted_rx.recv().unwrap();
            let second = scope.spawn(|| {
                started_tx.send(()).unwrap();
                cache.update(|_| {
                    entered_tx.send(()).unwrap();
                    write_desktop_setting(
                        Some(root.path()),
                        DesktopSettingKey::PluginUiExtensions,
                        false,
                    )
                })
            });
            started_rx.recv().unwrap();
            let entered_early = entered_rx.recv_timeout(std::time::Duration::from_millis(50));
            release_tx.send(()).unwrap();
            first.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
            assert_eq!(
                entered_early,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            );
        });
        let current = cache.get();
        assert!(!current.plugin_ui_extensions_enabled);
        assert_eq!(
            current.plugin_ui_extension_grants,
            vec!["palette".to_string()]
        );
        assert_eq!(current, read_desktop_settings(Some(root.path())));
    }

    #[test]
    fn write_desktop_setting_preserves_unknown_fields() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = create_temp_case_dir("preserve");
        let path = state_path(&root);
        fs::create_dir_all(path.parent().expect("state parent")).expect("create state parent");
        fs::write(
            &path,
            r#"{"locale":"zh-CN","updateChannel":"nightly","silentLaunch":false}"#,
        )
        .expect("write state");

        let updated = write_desktop_setting(Some(&root), DesktopSettingKey::SilentLaunch, true)
            .expect("write setting");

        assert!(updated.silent_launch);
        let raw = fs::read_to_string(&path).expect("read state");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("parse state");
        assert_eq!(
            parsed.get("locale").and_then(|value| value.as_str()),
            Some("zh-CN")
        );
        assert_eq!(
            parsed.get("updateChannel").and_then(|value| value.as_str()),
            Some("nightly")
        );
        assert_eq!(
            parsed.get("silentLaunch").and_then(|value| value.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn invalid_state_falls_back_to_defaults_and_write_resets_object() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = create_temp_case_dir("invalid");
        let path = state_path(&root);
        fs::create_dir_all(path.parent().expect("state parent")).expect("create state parent");
        fs::write(&path, "not-json").expect("write invalid state");

        assert_eq!(
            read_desktop_settings(Some(&root)),
            DesktopSettings::default()
        );

        let updated = write_desktop_setting(Some(&root), DesktopSettingKey::CloseToTray, false)
            .expect("write setting");

        assert!(!updated.close_to_tray);
        let raw = fs::read_to_string(&path).expect("read state");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("parse reset state");
        assert_eq!(
            parsed.get("closeToTray").and_then(|value| value.as_bool()),
            Some(false)
        );
    }

    #[test]
    fn plugin_ui_extensions_default_to_enabled_without_any_grants() {
        let settings = DesktopSettings::default();

        assert!(settings.plugin_ui_extensions_enabled);
        assert!(settings.plugin_ui_extension_grants.is_empty());
    }

    #[test]
    fn plugin_ui_extension_grants_roundtrip_sorted_and_preserves_unknown_fields() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().expect("temp root");
        let path = state_path(root.path());
        fs::create_dir_all(path.parent().expect("state parent")).expect("create state parent");
        fs::write(&path, r#"{"locale":"zh-CN"}"#).expect("write state");

        grant_plugin_ui_extension(Some(root.path()), "zeta_plugin").expect("grant zeta");
        let updated =
            grant_plugin_ui_extension(Some(root.path()), "alpha_plugin").expect("grant alpha");
        let duplicate =
            grant_plugin_ui_extension(Some(root.path()), "alpha_plugin").expect("duplicate grant");

        assert_eq!(
            updated.plugin_ui_extension_grants,
            vec!["alpha_plugin".to_string(), "zeta_plugin".to_string()]
        );
        assert_eq!(
            duplicate.plugin_ui_extension_grants,
            updated.plugin_ui_extension_grants
        );
        assert_eq!(read_desktop_settings(Some(root.path())), duplicate);
        let raw = fs::read_to_string(path).expect("read state");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("parse state");
        assert_eq!(
            parsed.get("locale").and_then(|value| value.as_str()),
            Some("zh-CN")
        );
        assert_eq!(
            parsed
                .get("pluginUiExtensionsEnabled")
                .and_then(|value| value.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn clearing_plugin_ui_extension_grants_does_not_change_master_switch() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().expect("temp root");
        grant_plugin_ui_extension(Some(root.path()), "palette").expect("grant plugin");
        write_desktop_setting(
            Some(root.path()),
            DesktopSettingKey::PluginUiExtensions,
            false,
        )
        .expect("disable extensions");

        let updated = clear_plugin_ui_extension_grants(Some(root.path())).expect("clear grants");

        assert!(updated.plugin_ui_extension_grants.is_empty());
        assert!(!updated.plugin_ui_extensions_enabled);
        assert_eq!(read_desktop_settings(Some(root.path())), updated);
    }

    #[test]
    fn locale_updates_replace_state_without_modifying_the_previous_file() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().unwrap();
        grant_plugin_ui_extension(Some(root.path()), "palette").unwrap();
        let path = state_path(root.path());
        let previous = fs::read(&path).unwrap();
        let snapshot = root.path().join("previous-state.json");
        fs::hard_link(&path, &snapshot).unwrap();

        crate::shell_locale::write_cached_shell_locale(Some("en-US"), Some(root.path())).unwrap();

        assert_eq!(fs::read(snapshot).unwrap(), previous);
        let parsed: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(parsed["locale"], "en-US");
        assert_eq!(
            parsed["pluginUiExtensionGrants"],
            serde_json::json!(["palette"])
        );
    }

    #[test]
    fn failed_locale_staging_preserves_existing_settings() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().unwrap();
        let original = grant_plugin_ui_extension(Some(root.path()), "palette").unwrap();
        let path = state_path(root.path());
        let previous = fs::read(&path).unwrap();
        fs::create_dir(path.with_extension("json.tmp")).unwrap();

        assert!(
            crate::shell_locale::write_cached_shell_locale(Some("en-US"), Some(root.path()))
                .is_err()
        );
        assert_eq!(fs::read(path).unwrap(), previous);
        assert_eq!(read_desktop_settings(Some(root.path())), original);
    }

    #[test]
    fn concurrent_plugin_ui_toggles_restore_original_value() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().unwrap();
        let original = grant_plugin_ui_extension(Some(root.path()), "palette").unwrap();
        let cache = DesktopSettingsCache::new(original.clone());
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        cache.update(|current| {
                            write_desktop_setting(
                                Some(root.path()),
                                DesktopSettingKey::PluginUiExtensions,
                                !current.plugin_ui_extensions_enabled,
                            )
                        })
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap().unwrap();
            }
        });
        assert_eq!(cache.get(), original);
        assert_eq!(read_desktop_settings(Some(root.path())), original);
    }

    #[test]
    fn concurrent_state_writers_preserve_grants_switch_locale_and_channel() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = tempfile::tempdir().expect("temp root");
        let path = state_path(root.path());
        fs::create_dir_all(path.parent().expect("state parent")).unwrap();
        fs::write(&path, r#"{"unrelated":42}"#).unwrap();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let grant = scope.spawn(|| {
                start.wait();
                for index in 0..24 {
                    grant_plugin_ui_extension(Some(root.path()), &format!("plugin_{index:02}"))?;
                }
                Ok::<_, String>(())
            });
            let toggle = scope.spawn(|| {
                start.wait();
                for _ in 0..24 {
                    write_desktop_setting(
                        Some(root.path()),
                        DesktopSettingKey::PluginUiExtensions,
                        false,
                    )?;
                }
                Ok::<_, String>(())
            });
            let locale = scope.spawn(|| {
                start.wait();
                for _ in 0..24 {
                    crate::shell_locale::write_cached_shell_locale(
                        Some("en-US"),
                        Some(root.path()),
                    )?;
                }
                Ok::<_, String>(())
            });
            let channel = scope.spawn(|| {
                start.wait();
                for _ in 0..24 {
                    crate::update_channel::write_cached_update_channel(
                        Some(crate::update_channel::UpdateChannel::Nightly),
                        Some(root.path()),
                    )?;
                }
                Ok::<_, String>(())
            });
            for thread in [grant, toggle, locale, channel] {
                thread.join().unwrap().expect("concurrent state write");
            }
        });
        let settings = read_desktop_settings(Some(root.path()));
        assert!(!settings.plugin_ui_extensions_enabled);
        assert_eq!(
            settings.plugin_ui_extension_grants,
            (0..24)
                .map(|index| format!("plugin_{index:02}"))
                .collect::<Vec<_>>()
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(parsed["locale"], "en-US");
        assert_eq!(parsed["updateChannel"], "nightly");
        assert_eq!(parsed["unrelated"], 42);
    }

    #[test]
    fn invalid_state_is_rewritten_to_defaults_on_read() {
        let _root_guard = EnvVarGuard::clear(crate::ASTRBOT_ROOT_ENV);
        let root = create_temp_case_dir("invalid-read-reset");
        let path = state_path(&root);
        fs::create_dir_all(path.parent().expect("state parent")).expect("create state parent");
        fs::write(&path, "not-json").expect("write invalid state");

        assert_eq!(
            read_desktop_settings(Some(&root)),
            DesktopSettings::default()
        );

        let raw = fs::read_to_string(&path).expect("read reset state");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("parse reset state");
        assert_eq!(
            parsed
                .get("launchAtLogin")
                .and_then(|value| value.as_bool()),
            Some(false)
        );
        assert_eq!(
            parsed.get("silentLaunch").and_then(|value| value.as_bool()),
            Some(false)
        );
        assert_eq!(
            parsed.get("closeToTray").and_then(|value| value.as_bool()),
            Some(true)
        );
    }
}
