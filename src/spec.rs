//! The containers matara-docker makes: names, env, volumes, files. Pure.

use crate::config::Config;
use crate::model::{File, Floor, Role, Run, Secret, Spec};

/// The user of the floor-services image; its token files belong to it.
pub const FLOOR_SERVICES_UID: u64 = 10001;
/// The runner's user, set on the container whatever the image says: a Floor's own image
/// (`runtime.docker.image`) may leave its user as root, and a runner never runs as root.
pub const RUNNER_USER: &str = "1000:1000";

/// The env floor-services reads (`src/config.rs` of matara-floor-services, main at 2612aa9). Set
/// `FLOOR_SERVICES_CONFIG_RS` to that file to check this list against it in the tests.
#[cfg(test)]
pub const FLOOR_SERVICES_READS: [&str; 11] = [
    "MATARA_URL",
    "MATARA_FLOOR_ID",
    "FLOOR_SERVICES_LISTEN",
    "FLOOR_SERVICES_TOKEN_FILE",
    "FLOOR_SERVICES_TOKENS_DIR",
    "FLOOR_SERVICES_LOG_FORMAT",
    "FLOOR_SERVICES_WORK_DIR",
    "FLOOR_SERVICES_URL",
    "WALGIT_URL",
    "WALGIT_TOKEN_FILE",
    "WALGIT_REPOSITORY_PREFIX",
];

/// The `MATARUNNER_` env the runner reads (`src/config.rs` of matarunner, main at f7d57b9); `MATARUNNER_CONFIG_RS`
/// checks it in the tests as above.
#[cfg(test)]
pub const RUNNER_READS: [&str; 9] = [
    "MATARUNNER_FLOOR_SERVICES_URL",
    "MATARUNNER_STATION_ID",
    "MATARUNNER_WORK_ITEM_ID",
    "MATARUNNER_LISTEN",
    "MATARUNNER_WORKDIR",
    "MATARUNNER_HOME",
    "MATARUNNER_LOG_FORMAT",
    "MATARUNNER_MODEL_PROXY_URL",
    "MATARUNNER_MODEL_PROXY_KEY",
];
const PORT: u16 = 8080;
const RUNNER_MEMORY: i64 = 2 << 30;
const RUNNER_CPUS: i64 = 1_000_000_000;
const FLOOR_SERVICES_MEMORY: i64 = 512 << 20;
const FLOOR_SERVICES_CPUS: i64 = 1_000_000_000;

/// Lowercase letters, digits and single '-', at most `max` long: a name Docker accepts, read by people.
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

/// The floor-services container's name, for people: it follows the Floor's name, so a rename replaces it.
pub fn floor_services_name(c: &Config, floor: &Floor) -> String {
    format!(
        "{}-fs-{}-{}",
        prefix(c),
        slug(&floor.name, 32),
        short(&floor.id, 6)
    )
}

/// The name runners reach their floor-services by: a network alias from ids only, so a Floor rename (which
/// replaces floor-services under a new container name) never cuts off running runners.
pub fn floor_services_host(c: &Config, floor: &str) -> String {
    format!("{}-fs-{floor}", c.instance)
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

/// One floor-services per Floor, on the Floor's own `serves` identity. Its tokens are files put into the
/// container before it starts (owned by its user, mode 0400); they are not in its env.
pub fn floor_services(c: &Config, f: &Floor, token: &Secret) -> Spec {
    let name = floor_services_name(c, f);
    let floor = f.id.as_str();
    let host = floor_services_host(c, floor);
    let url = format!("http://{host}:{PORT}");
    let mut e = env(&[
        ("MATARA_URL", &c.matara_url),
        ("MATARA_FLOOR_ID", floor),
        ("FLOOR_SERVICES_TOKEN_FILE", "/run/matara/token"),
        ("FLOOR_SERVICES_URL", &url),
        ("FLOOR_SERVICES_LOG_FORMAT", "json"),
        ("FLOOR_SERVICES_WORK_DIR", "/tmp"),
    ]);
    let file = |path: &str, content: &Secret| File {
        path: path.into(),
        content: content.clone(),
        uid: FLOOR_SERVICES_UID,
        mode: 0o400,
    };
    let mut files = vec![file("/run/matara/token", token)];
    if let Some((walgit_url, walgit_token)) = &c.walgit {
        e.extend(env(&[
            ("WALGIT_URL", walgit_url),
            ("WALGIT_TOKEN_FILE", "/run/matara/walgit-token"),
            ("WALGIT_REPOSITORY_PREFIX", floor),
        ]));
        files.push(file("/run/matara/walgit-token", walgit_token));
    }
    Spec {
        name,
        service: format!("floor-services-{}", slug(&f.name, 32)),
        aliases: vec![host],
        role: Role::FloorServices,
        floor: floor.into(),
        item: None,
        image: c.floor_services_image.clone(),
        image_id: String::new(),
        user: Some(format!("{FLOOR_SERVICES_UID}:{FLOOR_SERVICES_UID}")),
        env: e,
        volumes: Vec::new(),
        files,
        network: c.network.clone(),
        memory_bytes: FLOOR_SERVICES_MEMORY,
        nano_cpus: FLOOR_SERVICES_CPUS,
        // Docker restarts it on failure, with its own backoff (doubling, to a minute), and keeps its logs.
        restart_on_failure: true,
    }
}

/// The runner image of a Revision: `runtime.docker.image` when set, else the default.
pub fn runner_image(c: &Config, runtime: &serde_json::Value) -> String {
    runtime
        .pointer("/docker/image")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| c.runner_image.clone(), str::to_owned)
}

/// The runner of one Work Item. It talks only to its Floor's floor-services (and the model proxy, when one is
/// configured); it holds no Matara credential.
pub fn runner(c: &Config, floor: &str, run: &Run, image: &str) -> Spec {
    let name = runner_name(c, run);
    let fs = format!("http://{}:{PORT}", floor_services_host(c, floor));
    let listen = format!("0.0.0.0:{PORT}");
    let mut e = env(&[
        ("MATARUNNER_FLOOR_SERVICES_URL", &fs),
        ("MATARUNNER_STATION_ID", &run.supplying_station_id),
        ("MATARUNNER_WORK_ITEM_ID", &run.work_item_id),
        ("MATARUNNER_LISTEN", &listen),
        ("MATARUNNER_WORKDIR", "/work"),
        ("MATARUNNER_HOME", "/home/matarunner/.matarunner"),
        ("MATARUNNER_LOG_FORMAT", "json"),
    ]);
    if let Some((url, key)) = &c.model_proxy {
        e.extend(env(&[
            ("MATARUNNER_MODEL_PROXY_URL", url),
            ("MATARUNNER_MODEL_PROXY_KEY", key.expose()),
        ]));
    }
    Spec {
        volumes: vec![
            (format!("{name}-work"), "/work".into()),
            (format!("{name}-home"), "/home/matarunner".into()),
        ],
        name,
        service: format!("runner-{}", slug(&run.station_name, 32)),
        aliases: Vec::new(),
        role: Role::Runner,
        floor: floor.into(),
        item: Some(run.work_item_id.clone()),
        image: image.into(),
        image_id: String::new(),
        user: Some(RUNNER_USER.into()),
        env: e,
        files: Vec::new(),
        network: c.network.clone(),
        memory_bytes: RUNNER_MEMORY,
        nano_cpus: RUNNER_CPUS,
        // A runner that exits is a crash Matara hears of; matara-docker restarts it after the backoff.
        restart_on_failure: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub fn config() -> Config {
        Config {
            matara_url: "http://matara:8080".into(),
            admin_token: Secret::new("admin-secret"),
            instance: "md".into(),
            compose_project: None,
            network: "net".into(),
            runner_image: "matarunner".into(),
            floor_services_image: "floor-services".into(),
            state_dir: "/s".into(),
            poll: std::time::Duration::from_secs(5),
            walgit: Some(("http://walgit:8080".into(), Secret::new("walgit-secret"))),
            model_proxy: None,
        }
    }

    fn floor() -> Floor {
        Floor {
            id: "01a221cf-47ae-75a4-afdf-13077118f964".into(),
            name: "Product Development".into(),
        }
    }

    #[test]
    fn names_are_readable_and_short() {
        assert_eq!(slug("  Product   Development! ", 32), "product-development");
        assert_eq!(slug("QA & Design / Review", 32), "qa-design-review");
        assert_eq!(slug("Ünïcode only", 32), "n-code-only");
        assert_eq!(slug("!!!", 32), "x");
        assert_eq!(slug(&"a-".repeat(40), 9), "a-a-a-a-a");
        assert_eq!(short("01a221f6-9119-773b-8aef-c81b3a878dec", 8), "3a878dec");
        let mut c = config();
        let run: Run = serde_json::from_value(json!({
            "work_item_id": "01a221f6-9119-773b-8aef-c81b3a878dec", "floor_revision_id": "r",
            "supplying_station_id": "s", "station_name": "QA Design",
            "wanted": {"value": "running", "reason": null}, "actual": null
        }))
        .unwrap();
        let r = runner(&c, &floor().id, &run, "img");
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
            floor_services(&c, &floor(), &Secret::new("t")).name,
            "matara-stack-fs-product-development-18f964"
        );
        assert_eq!(
            runner(&c, &floor().id, &run, "img").name,
            "matara-stack-run-qa-design-3a878dec"
        );
        // Runners reach floor-services by an alias of ids, whatever the Floor is called.
        assert!(
            r.env
                .iter()
                .any(|(k, v)| k == "MATARUNNER_FLOOR_SERVICES_URL"
                    && v == "http://md-fs-01a221cf-47ae-75a4-afdf-13077118f964:8080")
        );
    }

    fn run_of(station: &str) -> Run {
        serde_json::from_value(json!({
            "work_item_id": "01a221f6-9119-773b-8aef-c81b3a878dec", "floor_revision_id": "r",
            "supplying_station_id": "s", "station_name": station,
            "wanted": {"value": "running", "reason": null}, "actual": null
        }))
        .unwrap()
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
        let f = Floor {
            id: floor().id,
            name: long.into(),
        };
        assert_eq!(
            floor_services_name(&c, &f),
            "md-fs-quality-assurance-and-release-en-18f964"
        );
    }

    #[test]
    fn names_and_labels_follow_the_compose_project_when_one_is_set() {
        use crate::docker::{INSTANCE, container_labels, volume_labels};
        let mut c = config();
        c.compose_project = Some("matara-trial".into());
        let r = runner(&c, &floor().id, &run_of("QA Design"), "img");
        assert_eq!(r.name, "matara-trial-run-qa-design-3a878dec");
        assert_eq!(r.volumes[0].0, "matara-trial-run-qa-design-3a878dec-work");
        let fs = floor_services(&c, &floor(), &Secret::new("t"));
        assert_eq!(fs.name, "matara-trial-fs-product-development-18f964");
        // The alias runners reach floor-services by stays on the instance, never the project.
        assert_eq!(fs.aliases, ["md-fs-01a221cf-47ae-75a4-afdf-13077118f964"]);
        let l = container_labels(&c.instance, c.compose_project.as_deref(), &r);
        let get = |k: &str| l.get(k).map(String::as_str);
        assert_eq!(
            get(INSTANCE),
            Some("md"),
            "the instance label is what is filtered on"
        );
        assert_eq!(get("com.docker.compose.project"), Some("matara-trial"));
        assert_eq!(get("com.docker.compose.service"), Some("runner-qa-design"));
        assert_eq!(get("com.docker.compose.container-number"), Some("1"));
        assert_eq!(get("com.docker.compose.oneoff"), Some("False"));
        assert_eq!(
            get("com.docker.compose.config-hash"),
            Some(r.hash().as_str())
        );
        assert_eq!(
            get("matara.work-item"),
            Some("01a221f6-9119-773b-8aef-c81b3a878dec")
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
        assert_eq!(
            runner_image(&c, &json!({"docker": {"image": "mine:dev"}})),
            "mine:dev"
        );
        assert_eq!(runner_image(&c, &json!({})), "matarunner");
        assert_eq!(
            runner_image(&c, &json!({"docker": {"image": ""}})),
            "matarunner"
        );
    }

    #[test]
    fn floor_services_tokens_are_files_not_env() {
        let s = floor_services(&config(), &floor(), &Secret::new("fs-secret"));
        assert!(s.env.iter().all(|(_, v)| !v.contains("secret")));
        assert_eq!(s.files.len(), 2);
        assert!(s.files.iter().all(|f| f.mode == 0o400));
        assert_eq!(s.name, "md-fs-product-development-18f964");
        assert_eq!(s.aliases, ["md-fs-01a221cf-47ae-75a4-afdf-13077118f964"]);
    }

    /// The names quoted in a config file, e.g. `var("WALGIT_URL")`.
    fn quoted(path: &str, prefixes: &[&str]) -> std::collections::BTreeSet<String> {
        let text = std::fs::read_to_string(path).unwrap();
        text.split('"')
            .skip(1)
            .step_by(2)
            .filter(|w| prefixes.iter().any(|p| w.starts_with(p)))
            .filter(|w| w.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn floor_services_is_given_only_env_it_reads() {
        let mut c = config();
        c.model_proxy = Some(("http://proxy".into(), Secret::new("k")));
        let s = floor_services(&c, &floor(), &Secret::new("t"));
        for (k, _) in &s.env {
            assert!(FLOOR_SERVICES_READS.contains(&k.as_str()), "{k}");
        }
        assert!(s.env.iter().any(|(k, _)| k == "WALGIT_REPOSITORY_PREFIX"));
        if let Ok(path) = std::env::var("FLOOR_SERVICES_CONFIG_RS") {
            let read = quoted(&path, &["MATARA_", "FLOOR_SERVICES_", "WALGIT_"]);
            for n in FLOOR_SERVICES_READS {
                assert!(read.contains(n), "floor-services no longer reads {n}");
            }
        }
    }

    #[test]
    fn the_runner_is_given_only_env_it_reads() {
        let mut c = config();
        c.model_proxy = Some(("http://proxy".into(), Secret::new("k")));
        let run: Run = serde_json::from_value(json!({
            "work_item_id": "w", "floor_revision_id": "r", "supplying_station_id": "s", "station_name": "Build",
            "wanted": {"value": "running", "reason": null}, "actual": null
        }))
        .unwrap();
        let s = runner(&c, "f1", &run, "img");
        for (k, _) in &s.env {
            assert!(RUNNER_READS.contains(&k.as_str()), "{k}");
        }
        assert_eq!(s.user.as_deref(), Some(RUNNER_USER));
        if let Ok(path) = std::env::var("MATARUNNER_CONFIG_RS") {
            let read = quoted(&path, &["MATARUNNER_"]);
            for n in RUNNER_READS {
                assert!(read.contains(n), "the runner no longer reads {n}");
            }
        }
    }

    #[test]
    fn a_new_token_changes_the_hash() {
        let c = config();
        let a = floor_services(&c, &floor(), &Secret::new("one"));
        let b = floor_services(&c, &floor(), &Secret::new("two"));
        assert_ne!(a.hash(), b.hash());
        assert_eq!(
            a.hash(),
            floor_services(&c, &floor(), &Secret::new("one")).hash()
        );
    }
}
