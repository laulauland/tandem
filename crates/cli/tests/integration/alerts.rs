//! The alerts and the operations guide name only what a real server reports.
//!
//! A metric or a label value that nobody reports gives no error in Prometheus:
//! the alert just never fires.

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

use jj_tandem_workspace::{Daemon, DaemonOptions, SnapshotOutcome};
use regex::Regex;
use tempfile::TempDir;

const RULES: &str = include_str!("../../../../deploy/prometheus/tandem.rules.yml");
const GUIDE: &str = include_str!("../../../../docs/operations.md");

const SAVED: &[u8] = b"exact bytes \x00\xff\n";

/// Labels that Prometheus adds, not the server.
const SCRAPE_LABELS: [&str; 2] = ["job", "instance"];

/// The values of each label of each series name.
#[derive(Default)]
struct Reported(BTreeMap<String, BTreeMap<String, BTreeSet<String>>>);

impl Reported {
    fn add(&mut self, page: &str) {
        let series = Regex::new(r"(?m)^(tandem_\w+)(?:\{(.*)\})? \S+$").unwrap();
        let label = Regex::new(r#"(\w+)="([^"]*)""#).unwrap();
        for series in series.captures_iter(page) {
            let labels = self.0.entry(series[1].to_string()).or_default();
            for label in label.captures_iter(series.get(2).map_or("", |labels| labels.as_str())) {
                let values = labels.entry(label[1].to_string()).or_default();
                values.insert(label[2].to_string());
            }
        }
    }

    /// Prose names a histogram without the suffix of its series.
    fn metric(&self, name: &str) -> Option<&BTreeMap<String, BTreeSet<String>>> {
        self.0
            .get(name)
            .or_else(|| self.0.get(&format!("{name}_bucket")))
    }

    fn has_label(&self, label: &str) -> bool {
        SCRAPE_LABELS.contains(&label) || self.0.values().any(|labels| labels.contains_key(label))
    }

    fn has_value(&self, label: &str, value: &str) -> bool {
        let mut values = self.0.values().filter_map(|labels| labels.get(label));
        values.any(|values| values.contains(value))
    }

    /// What `text` names and no server reports. `queries` is for PromQL, which
    /// knows only the full names of the series.
    fn unknown_names(&self, text: &str, queries: bool) -> Vec<String> {
        let selector = Regex::new(r"\b(tandem_\w+)(?:\{([^}]*)\})?").unwrap();
        let matcher = Regex::new(r#"(\w+)\s*(?:(?:=~|!~|!=|=)\s*"([^"]*)")?"#).unwrap();
        let mut unknown = Vec::new();
        for selector in selector.captures_iter(text) {
            let labels = if queries {
                self.0.get(&selector[1])
            } else {
                self.metric(&selector[1])
            };
            let Some(labels) = labels else {
                unknown.push(selector[1].to_string());
                continue;
            };
            let matchers = selector.get(2).map_or("", |matchers| matchers.as_str());
            for matcher in matcher.captures_iter(matchers) {
                let values = labels.get(&matcher[1]);
                // Each alternative by itself: one that is wrong is easy to miss.
                let pattern = matcher.get(2).map_or(".*", |pattern| pattern.as_str());
                for pattern in pattern.split('|') {
                    let whole = Regex::new(&format!("^(?:{pattern})$")).unwrap();
                    if !values
                        .is_some_and(|values| values.iter().any(|value| whole.is_match(value)))
                    {
                        unknown.push(format!("{}{{{}~{pattern}}}", &selector[1], &matcher[1]));
                    }
                }
            }
        }
        unknown
    }
}

fn code_spans(markdown: &str) -> impl Iterator<Item = &str> {
    // The odd parts are inside. A fence is three backticks, so it keeps the count.
    markdown.split('`').skip(1).step_by(2)
}

fn names(pattern: &str, text: &str) -> BTreeSet<String> {
    let pattern = Regex::new(pattern).unwrap();
    pattern
        .captures_iter(text)
        .map(|found| found[1].to_string())
        .collect()
}

#[test]
fn the_guide_explains_each_alert() {
    let alerts = names(r"(?m)^\s+- alert: (\w+)$", RULES);
    assert!(!alerts.is_empty());
    assert_eq!(alerts, names(r"(?m)^#+ (Tandem[A-Z]\w+)$", GUIDE));
}

struct Server {
    child: Child,
    addr: String,
}

impl Server {
    fn start(dir: &Path, name: &str) -> Self {
        let addr = common::free_addr();
        let bucket = dir.join("bucket");
        let args = ["--auth", "none", "--bucket", bucket.to_str().unwrap()];
        let child = common::spawn_forge_server(&dir.join(name), &addr, &args, &[], dir);
        Self { child, addr }
    }

    fn get(&self, path: &str) -> (u16, String) {
        let url = common::api_url(&self.addr, path);
        let answer = common::http_client().get(url).send().unwrap();
        (answer.status().as_u16(), answer.text().unwrap())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_real_server_reports_all_that_the_alerts_and_the_guide_name() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("bucket")).unwrap();
    let mut active = Server::start(dir, "active");
    common::wait_for_forge_server(&active.addr, &mut active.child);
    let standby = Server::start(dir, "standby");
    let start = Instant::now();
    while common::http_client()
        .get(common::api_url(&standby.addr, "/readyz"))
        .send()
        .is_err()
    {
        assert!(start.elapsed() < common::START_LIMIT);
        std::thread::sleep(Duration::from_millis(50));
    }

    let run = |cwd: &Path, args: &[&str]| common::run_tandem_in(cwd, args, dir);
    let ok = |cwd: &Path, args: &[&str]| {
        common::assert_ok(&run(cwd, args), &format!("tandem {args:?}"));
    };
    ok(dir, &["repo", "create", "--server", &active.addr, "app"]);
    let app = common::api_url(&active.addr, "/repos/app");
    ok(dir, &["clone", &app, "work", "--workspace", "work"]);
    let work = dir.join("work");
    std::fs::write(work.join("file.txt"), b"first").unwrap();
    ok(&work, &["describe", "-m", "a save"]);
    // A daemon does not save in the same way as a command.
    let settings = jj_lib::settings::UserSettings::from_config_and_home_dir(
        jj_lib::config::StackedConfig::with_defaults(),
        None,
    )
    .unwrap();
    let mut daemon = Daemon::open(&settings, &DaemonOptions::new(&work)).unwrap();
    std::fs::write(work.join("file.txt"), SAVED).unwrap();
    let outcome = daemon.snapshot_once().unwrap();
    assert!(
        matches!(outcome, SnapshotOutcome::Published(_)),
        "{outcome:?}"
    );
    drop(daemon);
    ok(&work, &["land", "workspace:work", "--server", &app]);
    ok(&work, &["repo", "compact", "--server", &app]);
    let saved = ["file", "show", "-r", "work@", "file.txt"];
    assert_eq!(run(&work, &saved).stdout, SAVED);

    // A bucket that fails for one repository.
    ok(dir, &["repo", "create", "--server", &active.addr, "broken"]);
    let broken = std::fs::read_dir(dir.join("bucket/repos"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().contains("broken"))
        .unwrap();
    let _ = std::fs::remove_dir_all(&broken);
    std::fs::write(&broken, b"not a directory").unwrap();
    let broken = common::api_url(&active.addr, "/repos/broken");
    let compact = ["repo", "compact", "--server", &broken];
    assert!(!run(dir, &compact).status.success());

    // What a load balancer and a lost client ask.
    assert_eq!(active.get("/readyz").0, 200);
    for path in ["/readyz", "/api/repos"] {
        assert_eq!(standby.get(path).0, 503, "{path}");
    }

    let mut reported = Reported::default();
    for server in [&active, &standby] {
        let (status, page) = server.get("/metrics");
        assert_eq!(status, 200);
        reported.add(&page);
    }
    let mut unknown = reported.unknown_names(RULES, true);
    let lone_label = Regex::new(r#"^(\w+)="([^"]*)"$"#).unwrap();
    for span in code_spans(GUIDE) {
        unknown.extend(reported.unknown_names(span, false));
        // The text names the metric before, and the span has only the label.
        if let Some(label) = lone_label.captures(span) {
            if !reported.has_value(&label[1], &label[2]) {
                unknown.push(span.to_string());
            }
        }
    }
    for labels in names(r"\b(?:by|on) \(([^)]*)\)", RULES) {
        let mut labels = labels.split(", ").map(str::to_string);
        unknown.extend(labels.find(|label| !reported.has_label(label)));
    }
    assert!(unknown.is_empty(), "no server reports {unknown:#?}");
}
