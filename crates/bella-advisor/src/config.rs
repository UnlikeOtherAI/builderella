//! The advisor's configuration file.

use crate::model::{Backend, HttpModel, Model};
use bella_net::PrivateFileMode;
use reqwest::Url;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The instructions every model gets unless the file names others.
const GUIDE: &str = include_str!("../guide.md");
const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_MODEL_NAME: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: {message}")]
    Invalid { path: PathBuf, message: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    cloud_projects: BTreeSet<String>,
    guide: Option<PathBuf>,
    models: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    #[serde(default)]
    local: bool,
    timeout_secs: Option<u64>,
    // A service that speaks the OpenAI chat completions API.
    url: Option<String>,
    model: Option<String>,
    api_key_env: Option<String>,
    api_key_file: Option<PathBuf>,
    #[serde(default)]
    options: serde_json::Map<String, serde_json::Value>,
    // Or a program that reads the prompt and prints the answer.
    command: Option<Vec<String>>,
}

/// Which models are asked, and what each may read.
pub struct Config {
    pub(crate) cloud_projects: BTreeSet<String>,
    pub(crate) guide: String,
    pub(crate) models: Vec<Model>,
}

impl Config {
    /// Read the file at `path`. Relative paths in it are relative to it.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let read = |path: &Path| {
            std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
                path: path.to_owned(),
                source,
            })
        };
        let text = read(path)?;
        let invalid = |message: String| ConfigError::Invalid {
            path: path.to_owned(),
            message,
        };
        let base = path.parent().unwrap_or(Path::new(""));
        let file: File = toml::from_str(&text).map_err(|error| invalid(error.to_string()))?;
        let guide = match &file.guide {
            Some(guide) => read(&base.join(guide))?,
            None => GUIDE.to_string(),
        };
        if file.models.is_empty() {
            return Err(invalid("no [[models]] are listed".into()));
        }
        let mut models: Vec<Model> = Vec::new();
        for entry in file.models {
            let name = entry.name.clone();
            let model =
                build(entry, base).map_err(|why| invalid(format!("model `{name}`: {why}")))?;
            if models.iter().any(|other| other.name == model.name) {
                return Err(invalid(format!("two models are named `{name}`")));
            }
            models.push(model);
        }
        Ok(Self {
            cloud_projects: file.cloud_projects,
            guide,
            models,
        })
    }

    /// What the operator should know before the first request.
    pub fn summary(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .models
            .iter()
            .map(|model| {
                format!(
                    "{}: {}, {}",
                    model.name,
                    model.place(),
                    if model.local {
                        "local: reads the output of every failed job"
                    } else {
                        "not local: reads no output of LAN-only jobs"
                    }
                )
            })
            .collect();
        if !self.cloud_projects.is_empty() && self.models.iter().any(|model| !model.local) {
            let projects: Vec<&str> = self.cloud_projects.iter().map(String::as_str).collect();
            lines.push(format!(
                "models that are not local also read LAN-only jobs of: {}",
                projects.join(", ")
            ));
        }
        lines
    }
}

fn build(entry: Entry, base: &Path) -> Result<Model, String> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b);
    if entry.name.is_empty() || entry.name.len() > MAX_MODEL_NAME || !entry.name.bytes().all(plain)
    {
        return Err(format!(
            "a name is 1 to {MAX_MODEL_NAME} letters, digits or any of `-_.:/`"
        ));
    }
    let timeout = entry.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
    if timeout == 0 {
        return Err("timeout_secs must be longer than zero".into());
    }
    let backend = match (&entry.url, &entry.command) {
        (Some(url), None) => Backend::Http(service(&entry, url, base)?),
        (None, Some(argv)) => {
            if argv.first().is_none_or(String::is_empty) {
                return Err("the command is empty".into());
            }
            if entry.model.is_some()
                || entry.api_key_env.is_some()
                || entry.api_key_file.is_some()
                || !entry.options.is_empty()
            {
                return Err(
                    "`model`, `api_key_env`, `api_key_file` and `options` belong to a `url`; a \
                     command takes them as arguments"
                        .into(),
                );
            }
            Backend::Command(argv.clone())
        }
        _ => return Err("give either a `url` or a `command`".into()),
    };
    Ok(Model {
        name: entry.name,
        local: entry.local,
        timeout: Duration::from_secs(timeout),
        backend,
    })
}

fn service(entry: &Entry, url: &str, base: &Path) -> Result<HttpModel, String> {
    let mut url = Url::parse(url).map_err(|error| format!("`{url}`: {error}"))?;
    let host = url.host_str().unwrap_or_default().to_string();
    let nearby = is_local_host(&host);
    match url.scheme() {
        "https" => {}
        "http" if nearby => {}
        "http" => {
            return Err(format!(
                "`{host}` is not on the local network, so it needs https"
            ));
        }
        _ => return Err("the url must start with https:// or http://".into()),
    }
    if entry.local && !nearby {
        return Err(format!(
            "`local = true`, but `{host}` is not an address on the local network"
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("put the key in `api_key_env` or `api_key_file`, not in the url".into());
    }
    url.path_segments_mut()
        .map_err(|()| "the url cannot be a base".to_string())?
        .pop_if_empty()
        .extend(["chat", "completions"]);
    let key = match (&entry.api_key_env, &entry.api_key_file) {
        (Some(_), Some(_)) => return Err("give one of `api_key_env` and `api_key_file`".into()),
        (Some(name), None) => Some(
            std::env::var(name)
                .map_err(|_| format!("the environment variable `{name}` is not set"))?,
        ),
        (None, Some(path)) => {
            let file = bella_net::read_private(&base.join(path)).map_err(|e| e.to_string())?;
            if let PrivateFileMode::TooOpen { .. } = file.mode {
                return Err(format!(
                    "{} is readable by other users; restrict it to its owner",
                    path.display()
                ));
            }
            Some(String::from_utf8(file.bytes).map_err(|_| "the key is not text".to_string())?)
        }
        (None, None) => None,
    };
    let model = entry
        .model
        .clone()
        .ok_or("say which `model` the service should run")?;
    HttpModel::new(
        url,
        model,
        key.as_deref().map(str::trim),
        &entry.options,
        nearby,
    )
}

/// Whether a host name can only mean this machine or its own network.
fn is_local_host(host: &str) -> bool {
    let address = host.trim_start_matches('[').trim_end_matches(']');
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            let [a, b, ..] = v4.octets();
            // 100.64.0.0/10 is what overlay networks such as Tailscale use.
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (a == 100 && (64..128).contains(&b))
        }
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()
        }
        Err(_) => {
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            !host.is_empty()
                && (!host.contains('.')
                    || [".local", ".lan", ".internal", ".home.arpa"]
                        .iter()
                        .any(|end| host.ends_with(end)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<Config, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("advisor.toml");
        std::fs::write(&path, text).unwrap();
        Config::load(&path).map_err(|error| error.to_string())
    }

    fn refused(text: &str, why: &str) {
        let error = load(text).err().unwrap_or_default();
        assert!(error.contains(why), "{error:?} should contain {why:?}");
    }

    #[test]
    fn many_services_side_by_side() {
        let config = load(
            r#"
            cloud_projects = ["open-source"]
            [[models]]
            name = "strata"
            url = "http://192.168.1.20:18080/v1"
            model = "local"
            local = true
            [[models]]
            name = "hosted"
            url = "https://api.example.com/v1/"
            model = "small"
            timeout_secs = 30
            options = { temperature = 0, reasoning_effort = "low" }
            [[models]]
            name = "codex"
            command = ["codex", "exec", "-"]
            "#,
        )
        .unwrap();
        let summary = config.summary();
        assert_eq!(summary.len(), 4, "{summary:?}");
        assert!(summary[0].contains("local: reads the output of every failed job"));
        assert!(summary[1].contains("https://api.example.com/v1/chat/completions"));
        assert!(summary[2].contains("codex") && summary[2].contains("not local"));
        assert!(config.guide.contains("END OF EXTRACT"));
    }

    #[test]
    fn a_remote_service_cannot_pass_as_local() {
        for host in ["api.example.com", "8.8.8.8", "[2001:db8::1]"] {
            refused(
                &format!("[[models]]\nname='a'\nurl='https://{host}/v1'\nmodel='m'\nlocal=true"),
                "not an address on the local network",
            );
            refused(
                &format!("[[models]]\nname='a'\nurl='http://{host}/v1'\nmodel='m'"),
                "needs https",
            );
        }
        for host in [
            "localhost",
            "maxis",
            "maxis.local",
            "10.0.0.4",
            "[::1]",
            "100.99.1.2",
        ] {
            load(&format!(
                "[[models]]\nname='a'\nurl='http://{host}:1/v1'\nmodel='m'\nlocal=true"
            ))
            .unwrap_or_else(|error| panic!("{host}: {error}"));
        }
    }

    #[test]
    fn mistakes_are_explained() {
        refused("models = []", "no [[models]]");
        refused("[[models]]\nname='a'", "either a `url` or a `command`");
        refused("[[models]]\nname='a b'\ncommand=['x']", "a name is");
        refused("[[models]]\nname='a'\ncommand=[]", "the command is empty");
        refused(
            "[[models]]\nname='a'\ncommand=['x']\nmodel='m'",
            "belong to a `url`",
        );
        refused("[[models]]\nname='a'\nurl='http://x/v1'", "which `model`");
        refused("[[models]]\nname='a'\ncommnad=['x']", "commnad");
        refused(
            "[[models]]\nname='a'\ncommand=['x']\n[[models]]\nname='a'\ncommand=['y']",
            "two models are named `a`",
        );
        refused(
            "[[models]]\nname='a'\nurl='https://x/v1'\nmodel='m'\napi_key_env='BELLA_NO_SUCH_KEY'",
            "`BELLA_NO_SUCH_KEY` is not set",
        );
        refused(
            "[[models]]\nname='a'\nurl='https://user:pw@x/v1'\nmodel='m'",
            "not in the url",
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_key_file_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "secret\n").unwrap();
        let config = dir.path().join("advisor.toml");
        std::fs::write(
            &config,
            "[[models]]\nname='a'\nurl='https://x/v1'\nmodel='m'\napi_key_file='key'",
        )
        .unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = Config::load(&config).err().unwrap().to_string();
        assert!(error.contains("readable by other users"), "{error}");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(Config::load(&config).is_ok());
    }
}
