//! `cfrg rename` on fixture repositories: the map, the dry run, `--apply`, `--check`, the lock proof and the skips. No network.
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const LOCK: &str = r#"{
  "nodes": {
    "nixsample": {
      "locked": {
        "narHash": "sha256-abc",
        "rev": "0123456789012345678901234567890123456789",
        "type": "git",
        "url": "https://forge.example/corbet-nix/nixsample-corbet-ch.git?rev=0123456789012345678901234567890123456789"
      },
      "original": {
        "type": "git",
        "url": "https://forge.example/corbet-nix/nixsample-corbet-ch.git"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A checkout with one file of every kind the tool treats differently, committed.
fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    for (path, text) in [
        ("flake.lock", LOCK),
        ("flake.nix", "inputs.nixsample.url = \"git+https://forge.example/corbet-nix/nixsample-corbet-ch.git\";\n# nixsample-corbet-ch\n"),
        ("docs/readme.md", "see corbet-nix/nixsample-corbet-ch and github:other-owner/nixsample-corbet-ch and ~/nix/nixsample-corbet-ch\ncnix-corbet-ch stays, nixsample-corbet-ch-v3 stays\n"),
        ("gitops/rendered/x.yaml", "corbet-nix/nixsample-corbet-ch\n"),
        ("todo/done/old.md", "corbet-nix/nixsample-corbet-ch\n"),
        ("notes/skip/x.md", "corbet-nix/nixsample-corbet-ch\n"),
    ] {
        let file = repo.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
    fs::write(
        repo.join("blob.bin"),
        b"\xff\xfecorbet-nix/nixsample-corbet-ch\n",
    )
    .unwrap();
    git(dir.path(), &["init", "-q", "repo"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fixture"]);
    let map = dir.path().join("map.tsv");
    fs::write(
        &map,
        "# map\ncorbet-nix/nixsample-corbet-ch\tcorbet-nix/nixsample\n",
    )
    .unwrap();
    (dir, repo, map)
}

fn cfrg(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cfrg"))
        .arg("rename")
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap()
}

fn tree(map: &Path, repo: &Path, extra: &[&str]) -> Output {
    let mut args = vec!["tree", "--map", map.to_str().unwrap()];
    args.extend_from_slice(extra);
    args.push(repo.to_str().unwrap());
    cfrg(&args)
}

fn report(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn a_dry_run_reports_and_writes_nothing() {
    let (_dir, repo, map) = fixture();
    let out = tree(&map, &repo, &["--exclude", "notes/skip/"]);
    assert!(out.status.success());
    let r = report(&out);
    assert_eq!(r["mode"], "dry-run");
    // flake.lock 2 + flake.nix 2 + readme 1 (the own-organisation path; the other-owner and the local path are kept)
    assert_eq!(r["replacements"], 5);
    let c = &r["checkouts"][0];
    assert_eq!(c["files_changed"], 3);
    assert_eq!(c["kept"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read_to_string(repo.join("flake.lock")).unwrap(), LOCK);
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.stdout.is_empty(), "the dry run touched the tree");
}

#[test]
fn apply_rewrites_the_urls_and_never_the_revisions_and_is_idempotent() {
    let (_dir, repo, map) = fixture();
    let out = tree(&map, &repo, &["--apply", "--exclude", "notes/skip/"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lock = fs::read_to_string(repo.join("flake.lock")).unwrap();
    assert_eq!(lock, LOCK.replace("nixsample-corbet-ch", "nixsample"));
    assert!(lock.contains("0123456789012345678901234567890123456789"));
    assert!(lock.contains("sha256-abc"));
    let readme = fs::read_to_string(repo.join("docs/readme.md")).unwrap();
    assert!(readme.contains("see corbet-nix/nixsample and"));
    assert!(readme.contains("github:other-owner/nixsample-corbet-ch"));
    assert!(readme.contains("~/nix/nixsample-corbet-ch"));
    assert!(readme.contains("cnix-corbet-ch stays, nixsample-corbet-ch-v3 stays"));
    // generated trees, history folders, excluded prefixes and binary files are never touched
    for kept in [
        "gitops/rendered/x.yaml",
        "todo/done/old.md",
        "notes/skip/x.md",
    ] {
        assert!(
            fs::read_to_string(repo.join(kept))
                .unwrap()
                .contains("nixsample-corbet-ch"),
            "{kept}"
        );
    }
    assert!(fs::read(repo.join("blob.bin"))
        .unwrap()
        .starts_with(b"\xff\xfe"));
    // a second run finds nothing, and --check agrees
    let again = report(&tree(
        &map,
        &repo,
        &["--allow-dirty", "--exclude", "notes/skip/"],
    ));
    assert_eq!(again["replacements"], 0);
    assert!(tree(&map, &repo, &["--check", "--exclude", "notes/skip/"])
        .status
        .success());
}

#[test]
fn check_fails_while_a_rewrite_is_due() {
    let (_dir, repo, map) = fixture();
    let out = tree(&map, &repo, &["--check"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("remain"));
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.stdout.is_empty());
}

#[test]
fn apply_refuses_a_dirty_checkout() {
    let (_dir, repo, map) = fixture();
    fs::write(repo.join("extra.txt"), "x").unwrap();
    git(&repo, &["add", "extra.txt"]);
    let out = tree(&map, &repo, &["--apply"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("uncommitted"));
    assert_eq!(fs::read_to_string(repo.join("flake.lock")).unwrap(), LOCK);
}

#[test]
fn a_flake_lock_that_is_not_json_stops_the_run() {
    let (_dir, repo, map) = fixture();
    fs::write(repo.join("flake.lock"), "not json nixsample-corbet-ch\n").unwrap();
    git(&repo, &["commit", "-q", "-am", "break"]);
    let out = tree(&map, &repo, &["--apply"]);
    assert!(!out.status.success());
    // nothing was written, not even the files that came before the broken one
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.stdout.is_empty());
}

#[test]
fn the_map_is_generated_from_a_forge_list_and_a_collision_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("forge.tsv");
    fs::write(
        &list,
        "# snapshot\norg\tname\tprivate\ncorbet-nix\tnixaa-corbet-ch\tno\ncorbet-nix\tnixbb\tno\ncorbet-nix\tcnix-corbet-ch\tno\ncorbet-web\tnixzz-corbet-ch\tno\n",
    )
    .unwrap();
    let out = cfrg(&[
        "map",
        "--list",
        list.to_str().unwrap(),
        "--strip-suffix",
        "-corbet-ch",
        "--name-prefix",
        "nix",
        "--org",
        "corbet-nix",
    ]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "corbet-nix/nixaa-corbet-ch\tcorbet-nix/nixaa\n"
    );
    fs::write(&list, "corbet-nix/nixaa-corbet-ch\ncorbet-nix/nixaa\n").unwrap();
    let out = cfrg(&[
        "map",
        "--list",
        list.to_str().unwrap(),
        "--strip-suffix",
        "-corbet-ch",
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("exists already"));
}
