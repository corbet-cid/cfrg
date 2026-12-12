//! `cfrg gate rename` against a scripted GitHub (a fake `curl`): the reads decide, the writes follow the creation pace, the
//! kill switch and GitHub's wait stop everything, and a repeated run is harmless. No network.
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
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
            "repos": {"o/new": {"lane": "bulk", "source": root.join("source")}},
            "state_dir": root.join("state"),
            "paused_dir": root.join("paused"),
            "kill_switch": root.join("kill")
        })
        .to_string(),
    )
    .unwrap();
    (dir, root)
}

/// A `curl` that answers by method and URL and logs `METHOD URL` per call. `script`: lines `METHOD path status body`.
fn fake_curl(root: &Path, script: &str) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(root.join("script"), script).unwrap();
    fs::write(
        bin.join("curl"),
        format!(
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in --dump-header) h=\"$2\"; shift;; --output) o=\"$2\"; shift;; --request) m=\"$2\"; shift;; --url) u=\"$2\"; shift;; esac; shift; done\n\
             echo \"$m $u\" >> '{log}'\npath=\"${{u#https://api.example}}\"\n\
             line=$(grep -F \"$m $path \" '{script}' | head -1)\nstatus=$(echo \"$line\" | cut -d' ' -f3)\nbody=$(echo \"$line\" | cut -d' ' -f4-)\n\
             printf 'HTTP/2 %s \\r\\n\\r\\n' \"$status\" > \"$h\"\nprintf '%s' \"$body\" > \"$o\"\nprintf '%s' \"$status\"\n",
            log = root.join("curl-log").display(),
            script = root.join("script").display()
        ),
    )
    .unwrap();
    fs::set_permissions(bin.join("curl"), fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn rename(root: &Path, bin: &Path, execute: bool) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cfrg"));
    cmd.current_dir(root).args([
        "gate",
        "--config",
        "cfg.json",
        "--api",
        "https://api.example",
        "rename",
        "o/old",
        "--to",
        "new",
    ]);
    if execute {
        cmd.arg("--execute");
    }
    cmd.env("CFRG_GITHUB_TOKEN", "dummy")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .output()
        .unwrap()
}

fn log(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join("curl-log"))
        .map_or(vec![], |t| t.lines().map(String::from).collect())
}

fn verdict(out: &Output) -> String {
    let v: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    v["verdict"].as_str().unwrap().to_string()
}

const HERE: &str =
    "GET /repos/o/old 200 {\"full_name\":\"o/old\",\"archived\":false}\nGET /repos/o/new 404 {}\n";

#[test]
fn a_dry_run_reads_twice_and_writes_nothing() {
    let (_d, root) = setup();
    let bin = fake_curl(&root, HERE);
    let out = rename(&root, &bin, false);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(verdict(&out), "would rename");
    assert_eq!(log(&root).len(), 2);
    assert!(log(&root).iter().all(|l| l.starts_with("GET ")));
    assert!(!root.join("state/ledger.jsonl").exists());
}

#[test]
fn execute_patches_once_and_counts_the_rename_with_the_creations() {
    let (_d, root) = setup();
    let script = format!("{HERE}PATCH /repos/o/old 200 {{\"name\":\"new\"}}\n");
    let bin = fake_curl(&root, &script);
    let out = rename(&root, &bin, true);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(verdict(&out), "renamed");
    assert_eq!(
        log(&root),
        [
            "GET https://api.example/repos/o/old",
            "GET https://api.example/repos/o/new",
            "PATCH https://api.example/repos/o/old"
        ]
    );
    let ledger = fs::read_to_string(root.join("state/ledger.jsonl")).unwrap();
    assert!(ledger.contains("\"kind\":\"rename\"") && ledger.contains("\"repo\":\"old\""));
    // the creation gap now holds the next write: a second rename right away is refused, before any write
    let again = rename(&root, &bin, true);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stdout).contains("creation gap"));
    assert_eq!(
        log(&root).iter().filter(|l| l.starts_with("PATCH")).count(),
        1
    );
}

#[test]
fn renames_use_up_the_daily_creation_budget() {
    let (_d, root) = setup();
    fs::create_dir_all(root.join("state")).unwrap();
    let t = now() - 3600;
    let lines: Vec<String> = (0..3)
        .map(|i| json!({"ts": t - i, "kind": "rename", "org": "o", "repo": format!("r{i}"), "lane": "bulk"}).to_string())
        .collect();
    fs::write(root.join("state/ledger.jsonl"), lines.join("\n") + "\n").unwrap();
    let bin = fake_curl(
        &root,
        &format!("{HERE}PATCH /repos/o/old 200 {{\"name\":\"new\"}}\n"),
    );
    let out = rename(&root, &bin, true);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("daily budget"));
    assert!(log(&root).iter().all(|l| l.starts_with("GET ")));
}

#[test]
fn an_already_renamed_copy_is_left_alone_and_the_run_is_repeatable() {
    let (_d, root) = setup();
    let bin = fake_curl(
        &root,
        "GET /repos/o/old 404 {}\nGET /repos/o/new 200 {\"full_name\":\"o/new\"}\n",
    );
    let out = rename(&root, &bin, true);
    assert!(out.status.success());
    assert_eq!(verdict(&out), "already renamed");
    assert!(log(&root).iter().all(|l| l.starts_with("GET ")));
    assert!(!root.join("state/ledger.jsonl").exists());
}

#[test]
fn a_taken_new_name_an_archived_copy_and_a_missing_copy_write_nothing() {
    let (_d, root) = setup();
    let bin = fake_curl(&root, "GET /repos/o/old 200 {\"full_name\":\"o/old\"}\nGET /repos/o/new 200 {\"full_name\":\"o/new\"}\n");
    let out = rename(&root, &bin, true);
    assert!(!out.status.success());
    assert_eq!(verdict(&out), "refused");
    let (_d, root) = setup();
    let bin = fake_curl(&root, "GET /repos/o/old 200 {\"full_name\":\"o/old\",\"archived\":true}\nGET /repos/o/new 404 {}\n");
    assert!(!rename(&root, &bin, true).status.success());
    let (_d, root) = setup();
    let bin = fake_curl(&root, "GET /repos/o/old 404 {}\nGET /repos/o/new 404 {}\n");
    let out = rename(&root, &bin, true);
    assert!(out.status.success());
    assert_eq!(verdict(&out), "no GitHub copy under either name");
}

#[test]
fn the_kill_switch_and_githubs_wait_stop_even_the_reads() {
    let (_d, root) = setup();
    let bin = fake_curl(&root, HERE);
    fs::write(root.join("kill"), "").unwrap();
    let out = rename(&root, &bin, true);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("kill switch"));
    assert!(log(&root).is_empty());
    fs::remove_file(root.join("kill")).unwrap();
    fs::create_dir_all(root.join("paused")).unwrap();
    let t = now();
    fs::write(
        root.join("paused/pace.json"),
        format!(
            r#"[{{"at":{t},"wait_until":{},"cause":"HTTP 429"}}]"#,
            t + 600
        ),
    )
    .unwrap();
    let out = rename(&root, &bin, true);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("GitHub asked to wait"));
    assert!(log(&root).is_empty());
}

#[test]
fn an_unlisted_pair_and_a_bad_name_are_refused_before_anything_is_read() {
    let (_d, root) = setup();
    let bin = fake_curl(&root, HERE);
    let out = Command::new(env!("CARGO_BIN_EXE_cfrg"))
        .current_dir(&root)
        .args([
            "gate",
            "--config",
            "cfg.json",
            "--api",
            "https://api.example",
            "rename",
            "o/x",
            "--to",
            "y",
        ])
        .env("CFRG_GITHUB_TOKEN", "dummy")
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("neither"));
    let out = Command::new(env!("CARGO_BIN_EXE_cfrg"))
        .current_dir(&root)
        .args([
            "gate", "--config", "cfg.json", "rename", "o/old", "--to", "a/b",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(log(&root).is_empty());
}
