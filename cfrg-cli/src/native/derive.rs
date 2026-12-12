//! The forge side of the derived placement (`cfrg::native::derive`): lists the repositories and organisations of the
//! source forge, probes `.gitattributes` of a repository that is about to get a row, and reports what was derived and
//! what is held. Reads only.
use super::creds::Creds;
use cfrg::{
    native::{
        derive::{resolve, routes_lfs, Outcome, Source},
        http::{expect, Auth, Request, Transport},
        Endpoint, Placement, Provider,
    },
    Result,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn get(
    io: &mut dyn Transport,
    endpoint: &Endpoint,
    path: String,
) -> Result<cfrg::native::http::Response> {
    io.send(Request {
        endpoint: endpoint.clone(),
        auth: Auth::Token,
        method: "GET",
        path,
        body: None,
        scope: format!("{}/api", endpoint.origin),
        creation: false,
    })
}

fn source_of(item: &Value) -> Result<Source> {
    Ok(Source {
        id: item["id"].as_u64().ok_or("Missing repository id")?,
        path: item["full_name"]
            .as_str()
            .ok_or("Missing repository name")?
            .to_string(),
        private: item["private"] == true,
        default_branch: item["default_branch"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        empty: item["empty"] == true,
        fork: item["fork"] == true,
        mirror: item["mirror"] == true,
    })
}

/// Every repository the token sees, or the one repository `only`. A declared `only` is asked for by its immutable id
/// (`only_id`, the row's `source_id`), so a repository renamed on Forgejo since the placement was written is still found
/// (asking by the old path answers HTTP 301).
pub fn list_sources(
    io: &mut dyn Transport,
    endpoint: &Endpoint,
    only: Option<&str>,
    only_id: Option<u64>,
) -> Result<Vec<Source>> {
    if let Some(path) = only {
        cfrg::native::path(path, false)?;
        let address = match only_id {
            Some(id) => format!("/api/v1/repositories/{id}"),
            None => format!("/api/v1/repos/{path}"),
        };
        let response = get(io, endpoint, address)?;
        if response.status == 404 {
            return Ok(Vec::new());
        }
        return Ok(vec![source_of(&expect(response, &[200])?)?]);
    }
    let mut all = Vec::new();
    let mut seen = BTreeSet::new();
    for page in 1..=100 {
        let body = expect(
            get(
                io,
                endpoint,
                format!("/api/v1/repos/search?limit=50&page={page}&sort=id&order=asc"),
            )?,
            &[200],
        )?;
        let data = body["data"]
            .as_array()
            .ok_or("Malformed Forgejo repository search")?;
        if data.is_empty() {
            return Ok(all);
        }
        for item in data {
            let source = source_of(item)?;
            if !seen.insert(source.id) {
                return Err("Repeated repository page".into());
            }
            all.push(source);
        }
    }
    Err("Forgejo repository pagination bound exceeded".into())
}

/// The declared row a selected `path` means: the row of that path or, for a path the placement does not carry, the row
/// whose `source_id` is that repository's id on Forgejo now (renamed since the placement was written: either name
/// selects it). Any other path is returned unchanged. Reads only.
pub fn declared_selection(
    io: &mut dyn Transport,
    placement: &Placement,
    path: &str,
) -> Result<String> {
    if placement.repositories.iter().any(|r| r.path == path) {
        return Ok(path.to_string());
    }
    cfrg::native::path(path, false)?;
    let response = get(io, &placement.source, format!("/api/v1/repos/{path}"))?;
    if response.status != 200 {
        return Ok(path.to_string());
    }
    let id = response.body["id"].as_u64();
    Ok(
        match placement
            .repositories
            .iter()
            .find(|r| Some(r.source_id) == id)
        {
            Some(row) => {
                eprintln!(
                    "{}",
                    json!({"event": "selected-by-id", "selected": path, "declared": row.path, "source_id": row.source_id})
                );
                row.path.clone()
            }
            None => path.to_string(),
        },
    )
}

/// Lowercase logins of the forge's organisations.
pub fn list_organizations(io: &mut dyn Transport, endpoint: &Endpoint) -> Result<BTreeSet<String>> {
    let mut all = BTreeSet::new();
    for page in 1..=20 {
        let body = expect(
            get(io, endpoint, format!("/api/v1/orgs?limit=50&page={page}"))?,
            &[200],
        )?;
        let data = body
            .as_array()
            .ok_or("Malformed Forgejo organization listing")?;
        if data.is_empty() {
            return Ok(all);
        }
        for item in data {
            if let Some(name) = item["username"].as_str().or_else(|| item["name"].as_str()) {
                all.insert(name.to_ascii_lowercase());
            }
        }
    }
    Err("Forgejo organization pagination bound exceeded".into())
}

fn base64_text(value: &str) -> Option<String> {
    let mut bits = 0u32;
    let mut count = 0;
    let mut bytes = Vec::new();
    for c in value
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
    {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(v);
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    String::from_utf8(bytes).ok()
}

/// Does the default branch route files through Git LFS? A missing `.gitattributes` is `false`.
fn uses_lfs(io: &mut dyn Transport, endpoint: &Endpoint, source: &Source) -> Result<bool> {
    let response = get(
        io,
        endpoint,
        format!(
            "/api/v1/repos/{}/contents/.gitattributes?ref={}",
            source.path, source.default_branch
        ),
    )?;
    if response.status == 404 {
        return Ok(false);
    }
    let body = expect(response, &[200])?;
    Ok(body["content"]
        .as_str()
        .and_then(base64_text)
        .is_some_and(|text| routes_lfs(&text)))
}

/// The path of a push mirror's remote address on `host` (`https://host/a/b.git`, `git@host:a/b.git`, `ssh://git@host/a/b.git`).
fn mirror_path(address: &str, host: &str) -> Option<String> {
    let rest = address.split_once("://").map_or(address, |(_, r)| r);
    let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
    // Bitbucket's SSH host is the same forge as `bitbucket.org`.
    let rest = rest
        .strip_prefix(cfrg::replicate::BITBUCKET_SSH_HOST)
        .filter(|_| host == "bitbucket.org")
        .or_else(|| rest.strip_prefix(host))?;
    let path = rest.trim_start_matches([':', '/']).trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    (!path.is_empty()).then(|| path.to_string())
}

/// A derived destination has no recorded name or identity. When the primary was renamed, its push mirror still points at the old
/// path: record that path and the destination's identity (GitLab project id, Bitbucket uuid), so the rename pass renames the copy
/// instead of creating a second one. Reads only; a failed lookup leaves the destination as derived (the copy is then created anew).
fn follow_renames(io: &mut dyn Transport, placement: &mut Placement, from: usize) -> Vec<Value> {
    let source = placement.source.clone();
    let mut found = Vec::new();
    for repo in placement.repositories.iter_mut().skip(from) {
        let mirrors = match get(
            io,
            &source,
            format!("/api/v1/repos/{}/push_mirrors?limit=50&page=1", repo.path),
        ) {
            Ok(r) if r.status == 200 => r.body,
            _ => continue,
        };
        for dest in repo.destinations.iter_mut().filter(|d| !d.pinned()) {
            let host = dest
                .endpoint
                .origin
                .trim_start_matches("https://")
                .trim_start_matches("api.")
                .to_string();
            let Some(old) = mirrors
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m["remote_address"].as_str())
                .find_map(|a| mirror_path(a, &host))
            else {
                continue;
            };
            if old.eq_ignore_ascii_case(&dest.path) {
                continue;
            }
            let (auth, path) = match dest.provider {
                Provider::Gitlab => (
                    Auth::PrivateToken,
                    format!("/api/v4/projects/{}", cfrg::native::encode(&old)),
                ),
                Provider::Bitbucket => (Auth::Bearer, format!("/2.0/repositories/{old}")),
                Provider::Github => continue,
            };
            let live = io.send(Request {
                endpoint: dest.endpoint.clone(),
                auth,
                method: "GET",
                path,
                body: None,
                scope: format!("{}/api", dest.endpoint.origin),
                creation: false,
            });
            let id = match (&live, dest.provider) {
                (Ok(r), Provider::Gitlab) if r.status == 200 => {
                    r.body["id"].as_u64().map(|i| i.to_string())
                }
                (Ok(r), Provider::Bitbucket) if r.status == 200 => {
                    r.body["uuid"].as_str().map(String::from)
                }
                _ => None,
            };
            if let Some(id) = id {
                found.push(json!({"state": "derived-rename", "source": repo.path, "provider": dest.provider, "from": old}));
                dest.repository_id = Some(id);
                dest.recorded_path = old;
            }
        }
    }
    found
}

/// Adds the derived rows to `placement` (a no-op without a `derive` policy). `only` limits the pass to one repository
/// (an event). Returns the report rows: one `derived` row and one `derive-hold` row per owner and provider.
pub fn apply(
    creds: &Creds,
    placement: &mut Placement,
    io: &mut dyn Transport,
    only: Option<&str>,
) -> Result<Vec<Value>> {
    if placement.derive.is_none() {
        return Ok(Vec::new());
    }
    let endpoint = placement.source.clone();
    let only_id = only.and_then(|path| {
        placement
            .repositories
            .iter()
            .find(|r| r.path == path)
            .map(|r| r.source_id)
    });
    let listing = list_sources(io, &endpoint, only, only_id)?;
    let organizations = list_organizations(io, &endpoint)?;
    let before = placement.repositories.len();
    let outcome: Outcome = resolve(placement, &listing, &organizations, &mut |s| {
        uses_lfs(io, &endpoint, s)
    })?;
    creds.credentialed(placement, before);
    let renames = follow_renames(io, placement, before);
    let mut rows = vec![json!({"state": "derived", "count": outcome.derived.len(),
        "repositories": outcome.derived, "skipped": outcome.skipped})];
    rows.extend(renames);
    for hold in &outcome.holds {
        eprintln!(
            "{}",
            json!({"event": "derive-hold", "owner": hold.owner, "provider": hold.provider,
            "reason": hold.reason, "repositories": hold.repositories.len()})
        );
        rows.push(
            json!({"state": "derive-hold", "owner": hold.owner, "provider": hold.provider,
            "reason": hold.reason, "repositories": hold.repositories}),
        );
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    use cfrg::native::http::Response;

    /// A forge with three repositories: a public and an LFS one of a mapped organisation, and a stray one.
    struct Forge {
        requests: Vec<String>,
    }

    impl Transport for Forge {
        fn send(&mut self, request: Request) -> Result<Response> {
            self.requests.push(request.path.clone());
            let ok = |body: Value| Ok(Response { status: 200, body });
            let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
            if path == "/api/v1/repos/search" {
                return ok(if query.contains("page=1") {
                    json!({"data": [
                        {"id": 1, "full_name": "corbet-infra/cnew", "private": false, "default_branch": "main"},
                        {"id": 2, "full_name": "corbet-infra/cbig", "private": true, "default_branch": "main"},
                        {"id": 3, "full_name": "corbet-other/z", "private": false, "default_branch": "main"}]})
                } else {
                    json!({"data": []})
                });
            }
            if path == "/api/v1/orgs" {
                return ok(if query.contains("page=1") {
                    json!([{"username": "corbet-infra"}, {"username": "corbet-other"}])
                } else {
                    json!([])
                });
            }
            if path.ends_with("/push_mirrors") {
                // cnew was renamed: its mirror still points at the old GitLab project.
                return ok(if path.contains("/cnew/") {
                    json!([{"remote_address": "https://gitlab.com/corbet-infra/oldname.git"}])
                } else {
                    json!([])
                });
            }
            if path == "/api/v4/projects/corbet-infra%2Foldname" {
                return ok(json!({"id": 55}));
            }
            if path == "/api/v1/repos/corbet-infra/cbig/contents/.gitattributes" {
                return ok(json!({"content": "KiBmaWx0ZXI9bGZzCg=="}));
            }
            assert!(path.ends_with("/contents/.gitattributes"), "{path}");
            Ok(Response {
                status: 404,
                body: Value::Null,
            })
        }
    }

    /// A forge on which repository 7 was renamed from `team/old` to `team/new`: the old path answers HTTP 301.
    struct Renamed {
        requests: Vec<String>,
    }

    impl Transport for Renamed {
        fn send(&mut self, request: Request) -> Result<Response> {
            self.requests.push(request.path.clone());
            let source = json!({"id": 7, "full_name": "team/new", "private": true, "default_branch": "main"});
            let (status, body) = match request.path.as_str() {
                "/api/v1/repos/team/old" => (301, Value::Null),
                "/api/v1/repos/team/new" | "/api/v1/repositories/7" => (200, source),
                "/api/v1/repos/team/stray" => (200, json!({"id": 9, "full_name": "team/stray"})),
                _ => (404, Value::Null),
            };
            Ok(Response { status, body })
        }
    }

    #[test]
    fn a_renamed_declared_repository_is_selected_and_listed_by_its_id() {
        let document = json!({"schema": 1, "source": {"origin": "https://forge.example", "token_env": "F"},
            "repositories": [{"path": "team/old", "source_id": 7, "private": true, "default_branch": "main",
                "content": "native-git", "hold": null, "destinations": []}]});
        let placement = Placement::from_document(document.to_string().as_bytes()).unwrap();
        let mut forge = Renamed {
            requests: Vec::new(),
        };
        // The declared path needs no request; the new name finds the declared row by the id it has on the forge.
        assert_eq!(
            declared_selection(&mut forge, &placement, "team/old").unwrap(),
            "team/old"
        );
        assert!(forge.requests.is_empty());
        assert_eq!(
            declared_selection(&mut forge, &placement, "team/new").unwrap(),
            "team/old"
        );
        // A repository that no row declares, or one the forge does not know, stays as it was asked for.
        for other in ["team/stray", "team/absent"] {
            assert_eq!(
                declared_selection(&mut forge, &placement, other).unwrap(),
                other
            );
        }
        // Asked for by its id, the declared repository is found under the name it has now; by its old path it is not.
        let found = list_sources(&mut forge, &placement.source, Some("team/old"), Some(7)).unwrap();
        assert_eq!((found[0].id, found[0].path.as_str()), (7, "team/new"));
        assert!(list_sources(&mut forge, &placement.source, Some("team/old"), None).is_err());
        assert_eq!(
            forge.requests.last().map(String::as_str),
            Some("/api/v1/repos/team/old")
        );
    }

    #[test]
    fn a_listing_becomes_derived_rows_and_one_hold_per_missing_mapping() {
        let template = |origin: &str, env: &str| {
            json!({"endpoint": {"origin": origin, "token_env": env}, "mirror_user": "1", "password_env": env,
                   "interval_seconds": 3600})
        };
        let document = json!({"schema": 1, "source": {"origin": "https://forge.example", "token_env": "F"},
            "repositories": [], "derive": {
                "gitlab": template("https://gitlab.com", "GL"), "bitbucket": template("https://api.bitbucket.org", "BB"),
                "owners": {"corbet-infra": {"gitlab": "7", "bitbucket": "CORE"}}}});
        let mut placement = Placement::from_document(document.to_string().as_bytes()).unwrap();
        let creds = Creds::new(None);
        let mut forge = Forge {
            requests: Vec::new(),
        };
        let rows = apply(&creds, &mut placement, &mut forge, None).unwrap();
        // The Bitbucket credential is not mounted here: its destinations are dropped like a declared one's.
        let found: Vec<_> = placement
            .repositories
            .iter()
            .map(|r| (r.path.as_str(), r.private, r.destinations.len()))
            .collect();
        assert_eq!(
            found,
            [
                ("corbet-infra/cnew", false, 1),
                ("corbet-infra/cbig", true, 1)
            ]
        );
        assert_eq!(
            placement.repositories[1].content,
            cfrg::native::Content::Lfs
        );
        assert_eq!(rows[0]["count"], 2);
        let renamed = &placement.repositories[0].destinations[0];
        assert_eq!(
            (
                renamed.repository_id.as_deref(),
                renamed.recorded_path.as_str()
            ),
            (Some("55"), "corbet-infra/oldname")
        );
        assert!(rows
            .iter()
            .any(|r| r["state"] == "derived-rename" && r["from"] == "corbet-infra/oldname"));
        assert!(placement.repositories[1].destinations[0]
            .repository_id
            .is_none());
        let holds: Vec<_> = rows
            .iter()
            .filter(|r| r["state"] == "derive-hold")
            .map(|r| (r["owner"].clone(), r["provider"].clone()))
            .collect();
        assert_eq!(
            holds,
            [
                (json!("corbet-other"), json!("gitlab")),
                (json!("corbet-other"), json!("bitbucket"))
            ]
        );
        // The probe ran for the two repositories that got a row only.
        assert_eq!(
            forge
                .requests
                .iter()
                .filter(|p| p.contains("/contents/"))
                .count(),
            2
        );
    }

    #[test]
    fn a_mirror_address_gives_its_destination_path() {
        for (address, host) in [
            ("https://gitlab.com/org/old.git", "gitlab.com"),
            ("git@gitlab.com:org/old.git", "gitlab.com"),
            ("ssh://git@bitbucket.org/org/old.git", "bitbucket.org"),
            ("ssh://git@ssh.bitbucket.org/org/old.git", "bitbucket.org"),
            ("git@ssh.bitbucket.org:org/old.git", "bitbucket.org"),
            (
                "https://x-token-auth@bitbucket.org/org/old",
                "bitbucket.org",
            ),
        ] {
            assert_eq!(
                mirror_path(address, host).as_deref(),
                Some("org/old"),
                "{address}"
            );
        }
        assert_eq!(
            mirror_path("https://github.com/org/old.git", "gitlab.com"),
            None
        );
    }

    #[test]
    fn base64_is_decoded_with_line_breaks_and_padding() {
        assert_eq!(base64_text("Kg==\n").as_deref(), Some("*"));
        assert_eq!(
            base64_text("KiBmaWx0ZXI9bGZz\nCg==").as_deref(),
            Some("* filter=lfs\n")
        );
        assert_eq!(base64_text("!!"), None);
    }
}
