//! The containers matara-docker makes: names, env, volumes, files. Pure.

use crate::config::Config;
use crate::model::{Run, Spec};

/// Set on the container even when the Revision image defaults to root.
pub const RUNNER_UID: u64 = 1000;
pub const RUNNER_USER: &str = "1000:1000";
pub const RUNNER_TOKEN_PATH: &str = "/run/matara/token";

pub const PAYLOAD_LAYOUT: &str = "v1";
pub const PAYLOAD_ROOT: &str = "/opt/matara";
pub const RUNNER_PATH: &str = "/opt/matara/v1/bin/matarunner";
pub const WORK: &str = "/work";
pub const HOME: &str = "/home/matarunner";
pub const STATION_ENV: &[(&str, &str)] = &[
    ("HOME", HOME),
    ("SHELL", "/bin/sh"),
    ("MATARUNNER_WORKDIR", WORK),
    ("MATARUNNER_HOME", "/home/matarunner/.matarunner"),
    (
        "MATARUNNER_CLAUDE_CODE_COMMAND",
        "/opt/matara/v1/bin/claude-agent-acp",
    ),
    ("MATARUNNER_CODEX_COMMAND", "/opt/matara/v1/bin/codex-acp"),
];

const PORT: u16 = 8080;
const RUNNER_MEMORY: i64 = 2 << 30;
const RUNNER_CPUS: i64 = 1_000_000_000;

/// Lowercase letters, digits and single '-', at most `max` long: a name Docker accepts, read by users.
pub fn slug(s: &str, max: usize) -> String {
    let mut out = String::new();
    for ch in s.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let mut out: String = out.chars().take(max).collect();
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() { "x".into() } else { out }
}

/// The last `n` letters and digits of an id: enough, next to a readable name, to tell two apart.
pub fn short(id: &str, n: usize) -> String {
    let hex: Vec<char> = id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    hex[hex.len().saturating_sub(n)..]
        .iter()
        .collect::<String>()
        .to_lowercase()
}

/// What container and volume names start with: the compose project when one is set, else the instance.
fn prefix(c: &Config) -> &str {
    c.compose_project.as_deref().unwrap_or(&c.instance)
}

pub fn runner_name(c: &Config, run: &Run) -> String {
    format!(
        "{}-run-{}-{}",
        prefix(c),
        slug(&run.station_name, 32),
        short(&run.work_item_id, 8)
    )
}

fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// The runner of one Work Item, using the launch details from its Floor's run list.
pub fn runner(c: &Config, floor: &str, run: &Run) -> Spec {
    let name = runner_name(c, run);
    let generation = run.next_run();
    let listen = format!("0.0.0.0:{PORT}");
    let mut e = env(&[
        ("MATARA_URL", &c.matara_url),
        ("MATARA_RUN", &generation.to_string()),
        ("MATARUNNER_RUNNER_TOKEN_FILE", RUNNER_TOKEN_PATH),
        ("MATARA_STATION_ID", &run.supplying_station_id),
        ("MATARA_WORK_ITEM_ID", &run.work_item_id),
        ("MATARUNNER_LISTEN", &listen),
        ("MATARUNNER_LOG_FORMAT", "json"),
    ]);
    e.extend(env(STATION_ENV));
    if let Some((url, key)) = &c.model_proxy {
        e.extend(env(&[
            ("MATARUNNER_MODEL_PROXY_URL", url),
            ("MATARUNNER_MODEL_PROXY_KEY", key.expose()),
        ]));
    }
    Spec {
        volumes: vec![
            (format!("{name}-work"), WORK.into()),
            (format!("{name}-home"), HOME.into()),
        ],
        name,
        service: format!("runner-{}", slug(&run.station_name, 32)),
        floor: floor.into(),
        item: run.work_item_id.clone(),
        generation,
        image: run
            .image
            .as_ref()
            .map(|image| image.trim())
            .filter(|image| !image.is_empty())
            .unwrap_or(&c.runner_image)
            .into(),
        image_id: String::new(),
        donor_image: c.runner_image.clone(),
        donor_id: String::new(),
        user: Some(RUNNER_USER.into()),
        env: e,
        network: c.network.clone(),
        memory_bytes: RUNNER_MEMORY,
        nano_cpus: RUNNER_CPUS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DesiredState, Secret};

    pub fn config() -> Config {
        Config {
            matara_url: "https://matara.example.com".into(),
            runtime_token: Secret::new("runtime-secret"),
            instance: "md".into(),
            compose_project: None,
            network: "net".into(),
            runner_image: "matarunner".into(),
            poll: std::time::Duration::from_secs(5),
            model_proxy: None,
        }
    }

    #[test]
    fn names_are_readable_and_short() {
        assert_eq!(slug("  Product   Development! ", 32), "product-development");
        assert_eq!(slug("QA & Design / Testing", 32), "qa-design-testing");
        assert_eq!(slug("Ünïcode only", 32), "n-code-only");
        assert_eq!(slug("!!!", 32), "x");
        assert_eq!(slug(&"a-".repeat(40), 9), "a-a-a-a-a");
        assert_eq!(short("018cc251-f400-7000-8000-00003a878dec", 8), "3a878dec");
        let mut c = config();
        let run = run_of("QA Design");
        let r = runner(&c, "floor-id", &run);
        assert_eq!(r.name, "md-run-qa-design-3a878dec");
        assert_eq!(r.service, "runner-qa-design");
        let vols: Vec<&str> = r.volumes.iter().map(|(v, _)| v.as_str()).collect();
        assert_eq!(
            vols,
            [
                "md-run-qa-design-3a878dec-work",
                "md-run-qa-design-3a878dec-home"
            ]
        );
        c.compose_project = Some("matara-stack".into());
        assert_eq!(
            runner(&c, "floor-id", &run).name,
            "matara-stack-run-qa-design-3a878dec"
        );
    }

    fn run_of(station: &str) -> Run {
        Run {
            work_item_id: "018cc251-f400-7000-8000-00003a878dec".into(),
            supplying_station_id: "station-id".into(),
            station_name: station.into(),
            desired_state: DesiredState {
                value: "running".into(),
                reason: None,
                run: 0,
            },
            state: None,
            image: None,
        }
    }

    #[test]
    fn a_long_name_is_cut_to_32_and_keeps_its_id_suffix() {
        let c = config();
        let long = "Quality Assurance and Release Engineering for Everything";
        let name = runner_name(&c, &run_of(long));
        assert_eq!(name, "md-run-quality-assurance-and-release-en-3a878dec");
        let middle = name
            .trim_start_matches("md-run-")
            .trim_end_matches("-3a878dec");
        assert_eq!(middle.len(), 32);
        // Cut where a '-' would end it: the cut part never ends in '-', so the suffix stays one '-' away.
        let at_dash = runner_name(&c, &run_of("Quality Assurance and ReleasesX Y"));
        assert_eq!(at_dash, "md-run-quality-assurance-and-releasesx-3a878dec");
    }

    #[test]
    fn names_and_labels_follow_the_compose_project_when_one_is_set() {
        use crate::docker::{INSTANCE, container_labels, volume_labels};
        let mut c = config();
        c.compose_project = Some("example-project".into());
        let r = runner(&c, "floor-id", &run_of("QA Design"));
        assert_eq!(r.name, "example-project-run-qa-design-3a878dec");
        assert_eq!(
            r.volumes[0].0,
            "example-project-run-qa-design-3a878dec-work"
        );
        let l = container_labels(&c.instance, c.compose_project.as_deref(), &r);
        let get = |k: &str| l.get(k).map(String::as_str);
        assert_eq!(
            get(INSTANCE),
            Some("md"),
            "the instance label is what is filtered on"
        );
        assert_eq!(get("com.docker.compose.project"), Some("example-project"));
        assert_eq!(get("com.docker.compose.service"), Some("runner-qa-design"));
        assert_eq!(get("com.docker.compose.container-number"), Some("1"));
        assert_eq!(get("com.docker.compose.oneoff"), Some("False"));
        assert_eq!(
            get("com.docker.compose.config-hash"),
            Some(r.hash().as_str())
        );
        assert_eq!(
            get("matara.work-item"),
            Some("018cc251-f400-7000-8000-00003a878dec")
        );
        let v = volume_labels(
            &c.instance,
            c.compose_project.as_deref(),
            &r,
            &r.volumes[0].0,
        );
        assert_eq!(v.get("com.docker.compose.volume"), Some(&r.volumes[0].0));
        assert_eq!(v.get(INSTANCE).map(String::as_str), Some("md"));
        // Without a project: no compose labels.
        let plain = container_labels(&c.instance, None, &r);
        assert!(plain.keys().all(|k| !k.starts_with("com.docker.compose")));
    }

    #[test]
    fn the_revision_names_the_runner_image_or_the_default_is_used() {
        let c = config();
        let mut run = run_of("Build");
        run.image = Some("mine:dev".into());
        assert_eq!(runner(&c, "f1", &run).image, "mine:dev");
        run.image = None;
        assert_eq!(runner(&c, "f1", &run).image, "matarunner");
        run.image = Some(" ".into());
        assert_eq!(runner(&c, "f1", &run).image, "matarunner");
    }

    #[test]
    fn the_runner_receives_direct_launch_and_model_proxy_settings() {
        let mut c = config();
        c.model_proxy = Some(("https://proxy.example.com".into(), Secret::new("proxy-key")));
        let mut run = run_of("Build");
        run.desired_state.run = 5;
        let s = runner(&c, "f1", &run);
        let env: std::collections::BTreeMap<_, _> = s
            .env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        assert_eq!(env["MATARA_URL"], c.matara_url);
        assert_eq!(env["MATARA_STATION_ID"], run.supplying_station_id);
        assert_eq!(env["MATARA_WORK_ITEM_ID"], run.work_item_id);
        assert_eq!(env["MATARA_RUN"], "5");
        for legacy_key in [
            "MATARUNNER_MATARA_URL",
            "MATARUNNER_STATION_ID",
            "MATARUNNER_WORK_ITEM_ID",
            "MATARUNNER_RUN",
        ] {
            assert!(!env.contains_key(legacy_key), "unexpected {legacy_key}");
        }
        assert_eq!(env["MATARUNNER_RUNNER_TOKEN_FILE"], "/run/matara/token");
        assert_eq!(
            env["MATARUNNER_MODEL_PROXY_URL"],
            "https://proxy.example.com"
        );
        assert_eq!(env["MATARUNNER_MODEL_PROXY_KEY"], "proxy-key");
        assert_eq!(s.user.as_deref(), Some("1000:1000"));
        assert_eq!(s.memory_bytes, 2 << 30);
        assert_eq!(s.nano_cpus, 1_000_000_000);
    }
}
