use std::fs;
use serde_json;

use crate::models::AppConfig;
use super::platform_manager;

const CONFIG_FILE: &str = "gui_config.json";

/// Load application configuration
pub fn load_app_config() -> Result<AppConfig, String> {
    let data_dir = platform_manager::get_data_dir()?;
    let config_path = data_dir.join(CONFIG_FILE);

    if !config_path.exists() {
        let config = AppConfig::new();
        let _ = save_app_config(&config);
        return Ok(config);
    }

    let content = fs::read_to_string(&config_path)
        .map_err(|e| format!("failed_to_read_config_file: {}", e))?;

    let config: AppConfig = serde_json::from_str(&content)
        .map_err(|e| format!("failed_to_parse_config_file: {}", e))?;

    Ok(config)
}

/// Update proxy_port in config file AND the runtime static.
/// The runtime static is what start_proxy() actually reads.
pub fn set_proxy_port(port: u16) -> Result<(), String> {
    // Update runtime static immediately (so start_proxy always uses correct port)
    crate::modules::proxy::set_proxy_port_static(port);
    // Persist to config file
    let mut config = load_app_config()?;
    config.proxy_port = port;
    save_app_config(&config)
}

/// Update proxy_host in config file AND the runtime static.
pub fn set_proxy_host(host: String) -> Result<(), String> {
    // Update runtime static immediately
    crate::modules::proxy::set_proxy_host_static(host.clone());
    // Persist to config file
    let mut config = load_app_config()?;
    config.proxy_host = host;
    save_app_config(&config)
}

/// Update upstream proxy URL in config file AND the runtime proxy client.
/// Pass `None` or empty string to clear the proxy (direct connection).
pub fn set_upstream_proxy_url(proxy_url: Option<String>) -> Result<(), String> {
    let normalized = proxy_url.filter(|u| !u.trim().is_empty());
    // Persist to config file
    let mut config = load_app_config()?;
    config.upstream_proxy_url = normalized.clone();
    save_app_config(&config)?;
    // Update runtime proxy client immediately
    crate::modules::proxy::update_proxy_client(normalized);
    Ok(())
}

/// Get the current upstream proxy URL from config.
pub fn get_upstream_proxy_url() -> Result<Option<String>, String> {
    let config = load_app_config()?;
    Ok(config.upstream_proxy_url)
}

/// Update the auto-switch flag in config.
///
/// This is the only place that flag is stored: `proxy.rs` reads it from
/// `AppConfig` on every request, so writing it anywhere else (e.g. the quota
/// window state) produced a second source of truth the proxy never consulted.
/// The new value takes effect on the next request — no restart needed.
pub fn set_auto_switch(enabled: bool) -> Result<(), String> {
    let mut config = load_app_config()?;
    config.auto_switch = enabled;
    save_app_config(&config)
}

/// Read the auto-switch flag from config.
pub fn get_auto_switch() -> Result<bool, String> {
    Ok(load_app_config()?.auto_switch)
}

/// Save application configuration
pub fn save_app_config(config: &AppConfig) -> Result<(), String> {
    let data_dir = platform_manager::get_data_dir()?;
    let config_path = data_dir.join(CONFIG_FILE);

    // Write using temp file + atomic replace for safety
    let temp_path = data_dir.join("gui_config.json.tmp");
    let content = serde_json::to_string_pretty(config)
        .map_err(|e| format!("failed_to_serialize_config: {}", e))?;

    fs::write(&temp_path, &content)
        .map_err(|e| format!("failed_to_write_config: {}", e))?;

    fs::rename(&temp_path, &config_path)
        .map_err(|e| format!("failed_to_rename_config: {}", e))?;

    Ok(())
}
