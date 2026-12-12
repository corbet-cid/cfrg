//! `cfrg gate create` without network: dry runs, lane and config validation, the kill switch, GitHub's
//! wait, the creation budgets and the creation gap.
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn setup() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(
        root.join("cfg.json"),
        json!({
            "repos": {
                "o/build": {"lane": "build", "source": root.join("source")},
                "o/bulk": {"lane": "bulk", "source": root.join("source")}
            },
            "state_dir": root.join("state"),
            "paused_dir": root.join("paused"),
            "kill_switch": root.join("kill")
        })
        .to_string(),
    )
    .unwrap();
    (dir, root)
}

fn gate(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cfrg"))
        .current_dir(root)
        .args(["gate", "--config", "cfg.json"])
        .args(args)
        .env_remove("CFRG_GITHUB_TOKEN")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap()
}

fn success(root: &Path, args: &[&str]) -> Value {
    let out = gate(root, args);
    assert!(
        out.status.success(),
        "cfrg gate {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn refused(root: &Path, args: &[&str]) -> String {
    let out = gate(root, args);
    assert!(!out.status.success(), "expected a refusal for {args:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn ledger(root: &Path, entries: &[(&str, &str, u64)]) {
    fs::create_dir_all(root.join("state")).unwrap();
    let lines: Vec<String> = entries
        .iter()
        .map(|(org, repo, ts)| {
            json!({"ts": ts, "kind": "create", "org": org, "repo": repo, "lane": "bulk"})
                .to_string()
        })
        .collect();
    fs::write(root.join("state/ledger.jsonl"), lines.join("\n") + "\n").unwrap();
}

#[test]
fn a_dry_run_prints_the_creation_and_needs_no_credential() {
    let (_dir, root) = setup();
    let out = success(
        &root,
        &["create", "o/bulk", "--private", "--description", "a mirror"],
    );
    assert_eq!(out["verdict"], "would create");
    assert_eq!(out["private"], true);
}

#[test]
fn an_unlisted_repository_is_refused() {
    let (_dir, root) = setup();
    assert!(refused(&root, &["create", "o/missing"]).contains("not listed"));
}

#[test]
fn a_long_or_control_description_is_refused() {
    let (_dir, root) = setup();
    let long = "x".repeat(351);
    assert!(refused(&root, &["create", "o/bulk", "--description", &long]).contains("350"));
    assert!(refused(&root, &["create", "o/bulk", "--description", "a\tb"]).contains("control"));
}

#[test]
fn the_kill_switch_and_githubs_wait_stop_a_creation_and_nothing_else_does() {
    let (_dir, root) = setup();
    fs::write(root.join("kill"), "").unwrap();
    assert!(refused(&root, &["create", "o/bulk"]).contains("kill switch"));
    fs::remove_file(root.join("kill")).unwrap();
    // The entry the old gate left for an organisation holds nothing.
    fs::create_dir_all(root.join("paused/o")).unwrap();
    assert_eq!(
        success(&root, &["create", "o/bulk"])["verdict"],
        "would create"
    );
    // GitHub's own wait does, until its time, and then it is over without anyone touching a file.
    let t = now();
    fs::write(
        root.join("paused/pace.json"),
        format!(
            r#"[{{"at":{t},"wait_until":{},"cause":"HTTP 429"}}]"#,
            t + 600
        ),
    )
    .unwrap();
    assert!(refused(&root, &["create", "o/bulk"]).contains("GitHub asked to wait"));
    fs::write(
        root.join("paused/pace.json"),
        format!(
            r#"[{{"at":{},"wait_until":{},"cause":"HTTP 429"}}]"#,
            t - 7200,
            t - 3600
        ),
    )
    .unwrap();
    assert_eq!(
        success(&root, &["create", "o/bulk"])["verdict"],
        "would create"
    );
}

#[test]
fn the_daily_creation_budgets_apply() {
    let (_dir, root) = setup();
    let old = now() - 3600;
    ledger(&root, &[("o", "a", old), ("o", "b", old), ("p", "c", old)]);
    // Two creations in this organisation are below the per-organisation default of 3, but the gap is free.
    assert_eq!(
        success(&root, &["create", "o/bulk"])["verdict"],
        "would create"
    );
    ledger(&root, &[("o", "a", old), ("o", "b", old), ("o", "c", old)]);
    assert!(refused(&root, &["create", "o/bulk"]).contains("organisation's daily budget"));
    ledger(
        &root,
        &[
            ("a", "a", old),
            ("b", "a", old),
            ("c", "a", old),
            ("d", "a", old),
            ("e", "a", old),
            ("f", "a", old),
        ],
    );
    assert!(refused(&root, &["create", "o/bulk"]).contains("overall daily budget"));
}

#[test]
fn two_creations_keep_their_gap() {
    let (_dir, root) = setup();
    ledger(&root, &[("o", "a", now() - 100)]);
    assert!(refused(&root, &["create", "o/bulk"]).contains("creation gap"));
    ledger(&root, &[("o", "a", now() - 400)]);
    assert_eq!(
        success(&root, &["create", "o/bulk"])["verdict"],
        "would create"
    );
}

// ---- GitHub's rate limit: the gate waits as GitHub says, halves its pace for an hour, and nothing waits for a person ----

/// A `curl` that answers every request with `status`, the header lines `headers` and the body `body`, and counts its calls.
fn fake_curl(root: &Path, status: u16, headers: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let calls = root.join("curl-calls");
    fs::write(
        bin.join("curl"),
        format!(
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in --dump-header) h=\"$2\"; shift;; --output) o=\"$2\"; shift;; esac; shift; done\n\
             echo call >> '{}'\nprintf 'HTTP/2 {status} \\r\\n{headers}\\r\\n' > \"$h\"\nprintf '%s' '{body}' > \"$o\"\nprintf {status}\n",
            calls.display()
        ),
    )
    .unwrap();
    fs::set_permissions(bin.join("curl"), fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn create_with(root: &Path, bin: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cfrg"))
        .current_dir(root)
        .args([
            "gate",
            "--config",
            "cfg.json",
            "create",
            "o/bulk",
            "--execute",
        ])
        .env("CFRG_GITHUB_TOKEN", "dummy")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .output()
        .unwrap()
}

fn calls(root: &Path) -> usize {
    fs::read_to_string(root.join("curl-calls")).map_or(0, |text| text.lines().count())
}

fn pace_of(root: &Path) -> Value {
    let out = gate(root, &["status"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["pace"].clone()
}

#[test]
fn a_rate_limit_answer_is_waited_out_exactly_and_the_pace_is_halved() {
    let (_dir, root) = setup();
    let bin = fake_curl(
        &root,
        429,
        "retry-after: 120\\r\\n",
        r#"{"message":"You have exceeded a secondary rate limit."}"#,
    );
    let out = create_with(&root, &bin);
    assert!(!out.status.success(), "the call fails, so the flush ends");
    assert_eq!(calls(&root), 1);
    let pace = pace_of(&root);
    let wait = pace["wait_seconds"].as_u64().unwrap();
    assert!(
        (100..=120).contains(&wait),
        "exactly what GitHub said: {pace}"
    );
    assert_eq!(pace["halvings"], 1);
    // The default budgets: 20 an hour and a 600 s gap per repository become 10 and 1200 s, a 300 s creation gap becomes 600 s.
    assert_eq!(pace["pushes_per_hour"], 10);
    assert_eq!(pace["repo_min_gap_secs"], 1200);
    assert_eq!(pace["create_min_gap_secs"], 600);
    // While GitHub's wait runs the gate does not ask GitHub anything at all.
    let again = create_with(&root, &bin);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stdout).contains("GitHub asked to wait"));
    assert_eq!(calls(&root), 1, "no request went out during the wait");
    // The wait and the halving end by themselves: the record of an answer from two hours ago holds nothing.
    let t = now();
    fs::write(
        root.join("paused/pace.json"),
        format!(
            r#"[{{"at":{},"wait_until":{},"cause":"HTTP 429"}}]"#,
            t - 7200,
            t - 7080
        ),
    )
    .unwrap();
    let pace = pace_of(&root);
    assert_eq!(
        (pace["wait_seconds"].clone(), pace["halvings"].clone()),
        (json!(0), json!(0))
    );
    assert_eq!(pace["pushes_per_hour"], 20);
}

#[test]
fn the_primary_limit_is_waited_out_until_its_reset_and_a_plain_refusal_is_no_rate_limit() {
    let (_dir, root) = setup();
    let reset = now() + 300;
    let bin = fake_curl(
        &root,
        403,
        &format!("x-ratelimit-remaining: 0\\r\\nx-ratelimit-reset: {reset}\\r\\n"),
        r#"{"message":"API rate limit exceeded"}"#,
    );
    assert!(!create_with(&root, &bin).status.success());
    let wait = pace_of(&root)["wait_seconds"].as_u64().unwrap();
    assert!(
        (298..=300).contains(&wait),
        "until x-ratelimit-reset: {wait}"
    );

    let (_dir, root) = setup();
    let bin = fake_curl(
        &root,
        403,
        "x-ratelimit-remaining: 4000\\r\\n",
        r#"{"message":"Resource not accessible by integration"}"#,
    );
    assert!(!create_with(&root, &bin).status.success());
    assert!(
        !root.join("paused/pace.json").exists(),
        "a permission refusal is an ordinary error"
    );
    let pace = pace_of(&root);
    assert_eq!(
        (pace["wait_seconds"].clone(), pace["halvings"].clone()),
        (json!(0), json!(0))
    );
}
