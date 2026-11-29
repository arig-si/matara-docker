//! Configuration from the environment.

use std::path::PathBuf;
use std::time::Duration;

use crate::model::Secret;

#[derive(Debug, Clone)]
pub struct Config {
    /// Matara's base URL as every container on the network reaches it, e.g. `http://matara:8080`.
    pub matara_url: String,
    /// The admin credential: used only to set up identities (Service Accounts, grants, tokens), and to list the
    /// Floors until the first grant gives matara-docker its own `runs` token.
    pub admin_token: Secret,
    /// This install, unique on the machine and in Matara: the `matara.instance` label on everything it makes (and
    /// the only label it touches), the prefix of container, volume and account names. Required, no default, so
    /// two installs never take each other's containers for strays.
    pub instance: String,
    /// The compose project to list its containers and volumes under (`com.docker.compose.*` labels), so they show
    /// with the rest of the install. Never used to find them: that is `matara.instance` alone.
    pub compose_project: Option<String>,
    /// The Docker network every container joins.
    pub network: String,
    /// The runner image when a Revision names none in `runtime.docker.image`.
    pub runner_image: String,
    pub floor_services_image: String,
    /// Where it keeps the tokens it minted.
    pub state_dir: PathBuf,
    pub poll: Duration,
    pub walgit: Option<(String, Secret)>,
    pub model_proxy: Option<(String, Secret)>,
}

fn read_secret(var: &str, path: &str) -> Result<Secret, String> {
    let s = std::fs::read_to_string(path).map_err(|e| format!("{var}: cannot read {path}: {e}"))?;
    let s = s.trim();
    if s.is_empty() {
        return Err(format!("{var}: {path} is empty"));
    }
    Ok(Secret::new(s))
}

impl Config {
    pub fn from_env() -> Result<Config, Vec<String>> {
        Config::from_vars(|k| std::env::var(k).ok())
    }

    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Config, Vec<String>> {
        let var = |k: &str| var(k).filter(|v| !v.trim().is_empty());
        let mut errors = Vec::new();
        let mut required = |k: &str, what: &str| {
            var(k).unwrap_or_else(|| {
                errors.push(format!("{k} is required: {what}"));
                String::new()
            })
        };
        let matara_url = required(
            "MATARA_URL",
            "Matara's base URL, as containers on the network reach it",
        )
        .trim_end_matches('/')
        .to_owned();
        let token_file = required(
            "MATARA_TOKEN_FILE",
            "a file holding an admin token of Matara",
        );
        let network = required(
            "MATARA_DOCKER_NETWORK",
            "the Docker network the stack runs on",
        );
        let runner_image = required("MATARA_DOCKER_RUNNER_IMAGE", "the default runner image");
        let floor_services_image = required(
            "MATARA_DOCKER_FLOOR_SERVICES_IMAGE",
            "the floor-services image",
        );
        let instance = required(
            "MATARA_DOCKER_INSTANCE",
            "a name for this install, unique on this machine",
        );
        if !instance.is_empty()
            && (instance.len() > 24
                || !instance
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
        {
            errors.push(
                "MATARA_DOCKER_INSTANCE must be at most 24 lowercase letters, digits and '-'"
                    .into(),
            );
        }
        let compose_project = var("MATARA_DOCKER_COMPOSE_PROJECT");
        if compose_project.as_deref().is_some_and(|p| {
            !p.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        }) {
            errors.push(
                "MATARA_DOCKER_COMPOSE_PROJECT must be lowercase letters, digits, '-' and '_'"
                    .into(),
            );
        }
        let state_dir = PathBuf::from(
            var("MATARA_DOCKER_STATE_DIR").unwrap_or_else(|| "/var/lib/matara-docker".into()),
        );
        let poll = match var("MATARA_DOCKER_POLL_SECONDS").map(|v| v.parse::<u64>()) {
            None => Duration::from_secs(5),
            Some(Ok(n)) if n > 0 => Duration::from_secs(n),
            Some(_) => {
                errors.push("MATARA_DOCKER_POLL_SECONDS must be a whole number above 0".into());
                Duration::ZERO
            }
        };
        let mut pair = |url: &str, file: &str| match (var(url), var(file)) {
            (None, None) => None,
            (Some(u), Some(f)) => match read_secret(file, &f) {
                Ok(s) => Some((u.trim_end_matches('/').to_owned(), s)),
                Err(e) => {
                    errors.push(e);
                    None
                }
            },
            _ => {
                errors.push(format!("{url} and {file} go together"));
                None
            }
        };
        let walgit = pair("WALGIT_URL", "WALGIT_TOKEN_FILE");
        let model_proxy = pair("MODEL_PROXY_URL", "MODEL_PROXY_KEY_FILE");
        let admin_token = if token_file.is_empty() {
            None
        } else {
            match read_secret("MATARA_TOKEN_FILE", &token_file) {
                Ok(s) => Some(s),
                Err(e) => {
                    errors.push(e);
                    None
                }
            }
        };
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(Config {
            matara_url,
            admin_token: admin_token.expect("checked above"),
            instance,
            compose_project,
            network,
            runner_image,
            floor_services_image,
            state_dir,
            poll,
            walgit,
            model_proxy,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_what_is_missing() {
        let e = Config::from_vars(|_| None).unwrap_err();
        assert!(e.iter().any(|e| e.starts_with("MATARA_URL")));
        assert!(e.iter().any(|e| e.starts_with("MATARA_DOCKER_NETWORK")));
        assert!(e.iter().any(|e| e.starts_with("MATARA_TOKEN_FILE")));
    }

    #[test]
    fn walgit_url_needs_its_token() {
        let e =
            Config::from_vars(|k| (k == "WALGIT_URL").then(|| "http://walgit".into())).unwrap_err();
        assert!(e.iter().any(|e| e.contains("go together")));
    }
}
