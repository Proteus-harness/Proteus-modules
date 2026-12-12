use anyhow::{Context, Result};
use serde_json::Value;

pub(super) fn expand_user_path(path: &str) -> std::path::PathBuf {
    expand_user_path_with_home(path, std::env::var_os("HOME").as_deref())
}

fn expand_user_path_with_home(path: &str, home: Option<&std::ffi::OsStr>) -> std::path::PathBuf {
    if let Some(home) = home {
        for prefix in ["~", "$HOME", "${HOME}"] {
            if path == prefix {
                return std::path::PathBuf::from(home);
            }
            if let Some(suffix) = path.strip_prefix(&format!("{prefix}/")) {
                return std::path::PathBuf::from(home).join(suffix);
            }
        }
    }
    std::path::PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_inputs_keep_their_values_without_retaining_the_profile() {
        let config = serde_json::json!({
            "api_key": null, "api_key_file": "later.json", "api_key_json_key": "slot",
            "api_key_env": "UNUSED_FIXTURE", "base_url": "https://example.invalid",
            "capabilities": {"supports_image_input": true},
        });
        let inputs = request_config(config);
        assert_eq!(
            inputs,
            serde_json::json!({
                "api_key_file": "later.json", "api_key_json_key": "slot", "api_key_env": "UNUSED_FIXTURE",
            })
        );
        assert!(request_config(serde_json::json!({"stream": true})).is_null());
    }

    #[test]
    fn worker_secret_paths_preserve_all_supported_home_forms() {
        let home = std::ffi::OsStr::new("/fixture-home");
        for prefix in ["~", "$HOME", "${HOME}"] {
            assert_eq!(
                expand_user_path_with_home(prefix, Some(home)),
                std::path::PathBuf::from(home)
            );
            assert_eq!(
                expand_user_path_with_home(&format!("{prefix}/secrets/key.json"), Some(home)),
                std::path::PathBuf::from("/fixture-home/secrets/key.json")
            );
            assert_eq!(
                expand_user_path_with_home(prefix, None),
                std::path::PathBuf::from(prefix)
            );
        }
    }
}

const API_KEY: &str = "api_key";
const API_KEY_FILE: &str = "api_key_file";
const API_KEY_JSON_KEY: &str = "api_key_json_key";
const API_KEY_ENV: &str = "api_key_env";

// API-key clients own their parsed settings. Preserve only the string inputs
// read below, without resolving a file or environment variable at startup.
pub(super) fn request_config(mut config: Value) -> Value {
    let Some(fields) = config.as_object_mut() else {
        return Value::Null;
    };
    fields.retain(|name, value| {
        value.is_string()
            && matches!(
                name.as_str(),
                API_KEY | API_KEY_FILE | API_KEY_JSON_KEY | API_KEY_ENV
            )
    });
    if fields.is_empty() {
        Value::Null
    } else {
        config
    }
}

pub fn read_secret_from_config(
    config: &Value,
    default_env: &str,
    json_key: &str,
) -> Result<String> {
    if let Some(value) = config.get(API_KEY).and_then(Value::as_str) {
        return Ok(value.to_owned());
    }

    if let Some(path) = config.get(API_KEY_FILE).and_then(Value::as_str) {
        let key = config
            .get(API_KEY_JSON_KEY)
            .and_then(Value::as_str)
            .unwrap_or(json_key);
        return read_secret_from_json_file(path, key);
    }

    let api_key_env = config
        .get(API_KEY_ENV)
        .and_then(Value::as_str)
        .unwrap_or(default_env);
    std::env::var(api_key_env)
        .with_context(|| format!("environment variable {api_key_env} is required"))
}

pub(super) fn read_base_url(config: &Value, default: &str) -> Result<String> {
    use std::borrow::Cow;

    let url = if let Some(value) = config.get("base_url").and_then(Value::as_str) {
        Cow::Borrowed(value)
    } else if let Some(path) = config.get("base_url_file").and_then(Value::as_str) {
        let key = config
            .get("base_url_json_key")
            .and_then(Value::as_str)
            .unwrap_or("base_url");
        Cow::Owned(read_secret_from_json_file(path, key)?)
    } else if let Some(name) = config.get("base_url_env").and_then(Value::as_str) {
        Cow::Owned(
            std::env::var(name)
                .with_context(|| format!("environment variable {name} is required"))?,
        )
    } else {
        Cow::Borrowed(default)
    };

    // Reuse owned values when possible; never retain a discarded slash suffix.
    Ok(if url.ends_with('/') {
        url.trim_end_matches('/').to_owned()
    } else {
        url.into_owned()
    })
}

fn read_secret_from_json_file(path: &str, key: &str) -> Result<String> {
    let path = expand_user_path(path);
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read secret file {}", path.display()))?;
    let json: Value = serde_json::from_str(&content)
        .with_context(|| format!("failed to parse secret file {}", path.display()))?;
    json.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .with_context(|| format!("secret key '{key}' is missing in {}", path.display()))
}
