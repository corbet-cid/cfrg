# Deployment

| Form | Where it is defined | Notes |
|---|---|---|
| Nix flake | `flake.nix` | outputs `cfrg`, `cfrg-serve` and `cfrg-serve-image` for `x86_64-linux` and `aarch64-linux`, and a NixOS module `nixosModules.default` with `programs.cfrg.enable`, which only puts `cfrg` on the system path. Services are the deployer's own configuration. |
| Container image | flake output `cfrg-serve-image` | a layered image (`dockerTools`) with the `cfrg-serve` binary and a CA bundle, nothing else, running as an unprivileged user (`65534:65534`). `nix build .#cfrg-serve-image` produces the archive for `docker load` or `podman load`. |
| Build from source | `cfrg-cli/Cargo.toml`, `cfrg-serve/Cargo.toml` | `cargo build --release -p cfrg-cli -p cfrg-serve`; the binaries are `cfrg` and `cfrg-serve`. Current stable Rust, no exact compiler pin (the workspace sets no `rust-version`). |

The `v0.4.0` release carries Linux x86_64 binaries of `cfrg` and `cfrg-serve`, the third-party programs listed in [release](release.md), and a `SHA256SUMS` file. For any other platform, build from the flake or from source.

## With Nix

```sh
nix build git+https://git.corbet.ch/corbet-cid/cfrg#cfrg-serve
nix build git+https://git.corbet.ch/corbet-cid/cfrg#cfrg
nix build git+https://git.corbet.ch/corbet-cid/cfrg#cfrg-serve-image && docker load < result
```

The [quick start](quickstart.md) runs the first of these end to end.

## From source

```sh
git clone https://git.corbet.ch/corbet-cid/cfrg.git
cd cfrg
cargo build --release -p cfrg-cli -p cfrg-serve
./target/release/cfrg source-revision      # the revision embedded at build time (CFRG_SOURCE_REVISION)
```

The four drivers (`cfgj`, `cghb`, `cglb`, `cbkt`) and `cqlt` are git dependencies, each pinned by revision in `Cargo.toml`.
A Nix build of those needs their hashes in `flake.nix` (`outputHashes`); the CI check `verify` evaluates the flake
packages so that a missing hash fails the push.

## Runtime requirements

* `git` (and `curl` 8.3 or newer for `cfrg bridge`, [contribution bridge](pr-bridge.md)).
* `cfrg native`: environment variables named in the placement (`token_env`, `password_env`) hold the tokens.
* `cfrg-serve`: a configuration file and a credentials directory ([configuration](configuration.md)), a TLS-terminated way
  to reach the `public` listener from GitHub and GitLab (the listener itself can serve TLS 1.3 from `tls_dir` or plain
  HTTP behind a terminator), and, for the relay, a PostgreSQL database whose connection is verified against a CA file.
* Persistent private storage for `--state` / `--state-dir`: rate windows, pacing, uncertain intents. Outside Git.

## Long-running modes

* `cfrg-serve serve` is the receiver: signed webhooks, in-process relay, release upload, wiki push. It stops on SIGTERM or
  SIGINT. Run it under any supervisor; the example in the quick start runs it as a background process.
* `cfrg serve` is the older land lane: signed webhooks and a periodic sweep drive landing and mirror verification. It is one
  process per state directory; a second one refuses to start ([serve](serve.md)).
* `cfrg daily` is one run for a scheduler to start ([configuration](configuration.md#daily-run-cfrg-daily)). cfrg ships no scheduler.

## Command events

Every command cfrg runs (`git`, `curl`, ...) writes one JSON event when it ends:
`{"event":"command","executable":"git","seconds":0.42,"exit_code":0}` (`exit_code` is `null` when a signal ended the
command). The variable `CFRG_COMMAND_EVENTS` chooses which:

| Value | Events written |
|---|---|
| unset, `all` or any other value | one per command (the default) |
| `failed` | only the commands that did not exit 0: a nonzero exit code, or a signal |

A long-running process that runs many commands, such as the contribution bridge (`cfrg bridge`), can set `failed` to keep one line per
successful call out of its log; a failed command still writes its event, and the operation that ran it still reports the
error. The setting is read when a command runner is created (`cfrg/src/process.rs`, tests `command_events_setting` and
`every_command_event_by_default_only_failures_when_asked`).
