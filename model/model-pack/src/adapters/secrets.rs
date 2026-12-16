use std::borrow::Cow;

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
    fn displayed_and_read_configured_sources_keep_the_same_priority() {
        let inline = serde_json::json!({"api_key":"", "api_key_file":"", "api_key_env":""});
        assert_eq!(API_KEY_SOURCE.displayed_key(&inline), "api_key");
        assert!(
            read_secret_from_config(&inline, "", "ignored")
                .unwrap()
                .is_empty()
        );

        let file = serde_json::json!({"api_key": null, "api_key_file": "", "api_key_env": ""});
        assert_eq!(API_KEY_SOURCE.displayed_key(&file), "api_key_file");
        assert!(
            read_secret_from_config(&file, "", "ignored")
                .unwrap_err()
                .to_string()
                .starts_with("failed to read secret file")
        );

        let endpoint = serde_json::json!({"base_url":"", "base_url_file":"", "base_url_env":""});
        assert_eq!(BASE_URL_SOURCE.displayed_key(&endpoint), "base_url");
        assert!(read_base_url(&endpoint, "ignored").unwrap().is_empty());

        let environment =
            serde_json::json!({"base_url":false, "base_url_file":null, "base_url_env":""});
        assert_eq!(BASE_URL_SOURCE.displayed_key(&environment), "base_url_env");
        assert_eq!(
            read_base_url(&environment, "ignored")
                .unwrap_err()
                .to_string(),
            "environment variable  is required"
        );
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

pub(super) const API_KEY_SOURCE: SourceFields =
    SourceFields::new("api_key", "api_key_file", "api_key_env", "api_key_json_key");
pub(super) const BASE_URL_SOURCE: SourceFields = SourceFields::new(
    "base_url",
    "base_url_file",
    "base_url_env",
    "base_url_json_key",
);

pub(super) struct SourceFields {
    priority: [&'static str; 3],
    json_key: &'static str,
}

impl SourceFields {
    const fn new(
        inline: &'static str,
        file: &'static str,
        environment: &'static str,
        json_key: &'static str,
    ) -> Self {
        Self {
            priority: [inline, file, environment],
            json_key,
        }
    }

    // Presence means a string, even empty. An unavailable selected source
    // remains an error rather than permission to try a different source.
    fn configured<'a>(&self, config: &'a Value) -> Option<(&'static str, &'a str)> {
        self.priority
            .into_iter()
            .find_map(|key| Some((key, config.get(key)?.as_str()?)))
    }

    // The editor highlights an explicitly selected source, not the implicit
    // runtime fallback. Building a form never reads files or variables.
    pub(super) fn displayed_key(&self, config: &Value) -> &'static str {
        self.configured(config)
            .map_or(self.priority[0], |(key, _)| key)
    }

    fn read<'a>(&self, config: &'a Value, default_json_key: &str) -> Result<Option<Cow<'a, str>>> {
        let [inline, file, _] = self.priority;
        Ok(Some(match self.configured(config) {
            Some((key, value)) if key == inline => Cow::Borrowed(value),
            Some((key, path)) if key == file => {
                let key = config
                    .get(self.json_key)
                    .and_then(Value::as_str)
                    .unwrap_or(default_json_key);
                Cow::Owned(read_secret_from_json_file(path, key)?)
            }
            Some((_, name)) => Cow::Owned(read_environment(name)?),
            None => return Ok(None),
        }))
    }
}

// API-key clients own their parsed settings. Preserve only the string inputs
// read below, without resolving a file or environment variable at startup.
pub(super) fn request_config(mut config: Value) -> Value {
    let Some(fields) = config.as_object_mut() else {
        return Value::Null;
    };
    let source = API_KEY_SOURCE;
    fields.retain(|name, value| {
        value.is_string() && (source.priority.contains(&name.as_str()) || name == source.json_key)
    });
    if fields.is_empty() {
        Value::Null
    } else {
        config
    }
}

fn read_environment(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("environment variable {name} is required"))
}

pub fn read_secret_from_config(
    config: &Value,
    default_env: &str,
    json_key: &str,
) -> Result<String> {
    match API_KEY_SOURCE.read(config, json_key)? {
        Some(secret) => Ok(secret.into_owned()),
        None => read_environment(default_env),
    }
}

pub(super) fn read_base_url(config: &Value, default: &str) -> Result<String> {
    let url = BASE_URL_SOURCE
        .read(config, "base_url")?
        .unwrap_or(Cow::Borrowed(default));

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
