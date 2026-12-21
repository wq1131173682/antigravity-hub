use std::fs;
use std::path::PathBuf;
use uuid::Uuid;
use crate::models::Platform;

// ── Path prefix rules ──

/// True for API version path segments: `v1`, `v2`, `v1beta`, ...
///
/// Such a segment must never be used as a platform `path_prefix`, because the
/// proxy treats `/<version>/...` as a UNIFIED request whose platform comes from
/// the body's `model` id. A platform named `v1` would make every unified request
/// ambiguous. Requires a digit straight after the `v`, so an ordinary prefix such
/// as `videos` remains usable.
pub fn is_version_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'v' || !bytes[1].is_ascii_digit() {
        return false;
    }
    bytes[1..].iter().all(|b| b.is_ascii_digit() || b.is_ascii_alphabetic())
}

/// Validate a platform `path_prefix`.
///
/// A prefix has to be usable as a URL path segment AND as the namespace in the
/// public model id `<prefix>:<model>`, so `/`, whitespace and `:` are rejected.
/// `except_platform_id` lets an update keep its own existing prefix.
pub fn validate_path_prefix(
    config: &crate::models::AppConfig,
    path_prefix: &str,
    except_platform_id: Option<&str>,
) -> Result<(), String> {
    let prefix = path_prefix.trim();
    if prefix.is_empty() {
        return Err("path_prefix must not be empty".to_string());
    }
    if prefix.contains('/') || prefix.contains('\\') {
        return Err(format!(
            "path_prefix '{}' must not contain a slash - it is a single URL path segment",
            prefix
        ));
    }
    if prefix.contains(':') {
        return Err(format!(
            "path_prefix '{}' must not contain ':' - that character separates the platform \
             namespace from the model name in public model ids",
            prefix
        ));
    }
    if prefix.chars().any(char::is_whitespace) {
        return Err(format!("path_prefix '{}' must not contain whitespace", prefix));
    }
    if is_version_segment(prefix) {
        return Err(format!(
            "path_prefix '{}' is reserved: '/{}/...' is the unified API root, whose platform is \
             chosen by the request's model id ('<platform>:<model>'). Pick another prefix.",
            prefix, prefix
        ));
    }
    if let Some(existing) = config
        .platforms
        .iter()
        .find(|p| p.path_prefix == prefix && Some(p.id.as_str()) != except_platform_id)
    {
        return Err(format!(
            "path_prefix '{}' is already used by platform '{}'",
            prefix, existing.name
        ));
    }
    Ok(())
}

// ── Platform CRUD ──

/// List all platforms (from AppConfig)
pub fn list_platforms(config: &crate::models::AppConfig) -> Vec<Platform> {
    let mut platforms = config.platforms.clone();
    platforms.sort_by_key(|p| p.sort_order);
    platforms
}

fn normalize_model_paths(paths: Vec<String>) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    for raw in paths {
        let path = raw.trim().trim_end_matches('/');
        if !path.starts_with('/') || path[1..].split('/').any(|part| {
            matches!(part, "" | "." | "..") || !part.bytes().all(|c| {
                c.is_ascii_alphanumeric() || b"-._~".contains(&c)
            })
        }) {
            return Err(format!("Invalid API path '{raw}'. Example: /team/v1"));
        }
        if !result.iter().any(|p| p == path) {
            result.push(path.to_owned());
        }
    }
    Ok(result)
}

/// Add a new platform
pub fn add_platform(
    config: &mut crate::models::AppConfig,
    name: String,
    base_url: String,
    path_prefix: String,
    notes: Option<String>,
    model_paths: Option<Vec<String>>,
) -> Result<Platform, String> {
    validate_path_prefix(config, &path_prefix, None)?;
    let id = Uuid::new_v4().to_string();
    let mut platform = Platform::new(id, name, base_url, path_prefix.trim().to_string());
    platform.model_paths = normalize_model_paths(model_paths.unwrap_or_default())?;
    platform.notes = notes;
    platform.sort_order = config.platforms.len() as i32;
    config.platforms.push(platform.clone());
    Ok(platform)
}

/// Update a platform
pub fn update_platform(
    config: &mut crate::models::AppConfig,
    platform_id: &str,
    name: Option<String>,
    base_url: Option<String>,
    path_prefix: Option<String>,
    notes: Option<String>,
    model_paths: Option<Vec<String>>,
) -> Result<Platform, String> {
    // Validate against the CURRENT config before borrowing the platform mutably.
    if let Some(ref prefix) = path_prefix {
        validate_path_prefix(config, prefix, Some(platform_id))?;
    }

    let platform = config.platforms.iter_mut()
        .find(|p| p.id == platform_id)
        .ok_or_else(|| format!("Platform not found: {}", platform_id))?;
    
    if let Some(paths) = model_paths {
        platform.model_paths = normalize_model_paths(paths)?;
    }
    if let Some(name) = name {
        platform.name = name;
    }
    if let Some(base_url) = base_url {
        platform.base_url = base_url;
    }
    if let Some(path_prefix) = path_prefix {
        platform.path_prefix = path_prefix.trim().to_string();
    }
    // Only touch `notes` when one was sent: the UI has no notes field, so an
    // unconditional assignment wiped the stored notes on every rename /
    // base-URL edit.
    if let Some(notes) = notes {
        platform.notes = Some(notes);
    }
    
    Ok(platform.clone())
}

/// Delete a platform and its keys
pub fn delete_platform(
    config: &mut crate::models::AppConfig,
    platform_id: &str,
) -> Result<(), String> {
    let pos = config.platforms.iter().position(|p| p.id == platform_id)
        .ok_or_else(|| format!("Platform not found: {}", platform_id))?;
    config.platforms.remove(pos);
    
    // Also delete all API keys for this platform. Through the keystore's own
    // locked entry point — load/modify/save from here raced with concurrent
    // key commands.
    let _ = super::keystore::delete_keys_for_platform(platform_id);
    
    Ok(())
}

/// Get data directory
pub fn get_data_dir() -> Result<PathBuf, String> {
    if let Ok(env_path) = std::env::var("ABV_DATA_DIR") {
        if !env_path.trim().is_empty() {
            let data_dir = PathBuf::from(env_path);
            if !data_dir.exists() {
                fs::create_dir_all(&data_dir)
                    .map_err(|e| format!("failed_to_create_custom_data_dir: {}", e))?;
            }
            return Ok(data_dir);
        }
    }

    let home = dirs::home_dir().ok_or("failed_to_get_home_dir")?;
    let data_dir = home.join(".antigravity_tools");
    if !data_dir.exists() {
        fs::create_dir_all(&data_dir).map_err(|e| format!("failed_to_create_data_dir: {}", e))?;
    }
    Ok(data_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::AppConfig;

    fn config_with(prefixes: &[&str]) -> AppConfig {
        let mut config = AppConfig::new();
        for (i, prefix) in prefixes.iter().enumerate() {
            config.platforms.push(Platform::new(
                format!("id-{}", i),
                format!("Platform {}", i),
                "https://example.com".to_string(),
                (*prefix).to_string(),
            ));
        }
        config
    }

    #[test]
    fn test_accepts_ordinary_prefixes() {
        let config = config_with(&["sensenova"]);
        for ok in ["glm", "videos", "v", "codex-2", "my_platform"] {
            assert!(
                validate_path_prefix(&config, ok, None).is_ok(),
                "'{}' must be a valid path prefix",
                ok
            );
        }
    }

    /// A prefix like `v1` would collide with the unified API root: the proxy
    /// treats `/v1/...` as "platform comes from the model namespace", so a
    /// platform reachable at `/v1` could never be addressed reliably.
    #[test]
    fn test_rejects_version_like_prefix() {
        let config = config_with(&[]);
        for bad in ["v1", "v2", "v1beta", "v10"] {
            let err = validate_path_prefix(&config, bad, None)
                .expect_err(&format!("'{}' must be rejected", bad));
            assert!(err.contains("reserved"), "error must explain why, got: {}", err);
        }
    }

    #[test]
    fn test_rejects_colon_slash_whitespace_and_empty() {
        let config = config_with(&[]);
        for bad in [r"a:b", r"a/b", r"a\b", "a b", ""] {
            assert!(
                validate_path_prefix(&config, bad, None).is_err(),
                "'{}' must be rejected",
                bad
            );
        }
    }

    #[test]
    fn test_rejects_duplicate_prefix_but_allows_self() {
        let config = config_with(&["sensenova", "glm"]);
        assert!(
            validate_path_prefix(&config, "glm", None).is_err(),
            "a prefix already in use must be rejected"
        );
        // Updating the platform that owns the prefix with the same value is fine.
        assert!(
            validate_path_prefix(&config, "glm", Some("id-1")).is_ok(),
            "a platform may keep its own prefix"
        );
    }

    #[test]
    fn test_update_platform_validates_prefix() {
        let mut config = config_with(&["sensenova", "glm"]);
        let err = update_platform(
            &mut config,
            "id-0",
            None,
            None,
            Some("glm".to_string()),
            None,
            None,
        )
        .expect_err("renaming onto another platform's prefix must fail");
        assert!(err.contains("already used"), "got: {}", err);

        // The rejected update must not have mutated the config.
        assert_eq!(config.platforms[0].path_prefix, "sensenova");
    }

    #[test]
    fn test_add_platform_validates_and_trims_prefix() {
        let mut config = config_with(&[]);
        assert!(
            add_platform(
                &mut config,
                "SenseNova".into(),
                "https://example.com".into(),
                " v1 ".into(),
                None,
                None
            )
            .is_err(),
            "a version-like prefix must be rejected on add"
        );

        let added = add_platform(
            &mut config,
            "SenseNova".into(),
            "https://example.com".into(),
            " sensenova ".into(),
            None,
            None,
        )
        .expect("ordinary prefix must be accepted");
        assert_eq!(added.path_prefix, "sensenova", "prefix must be trimmed");
    }
}
