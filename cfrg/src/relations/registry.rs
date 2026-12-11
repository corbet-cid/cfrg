//! The names registry: which family a repository belongs to, which letter it carries and what
//! the letter means.
//!
//! Pure; it reads the text of the registry repository's files, which the caller hands over:
//!
//! | File | What is read |
//! |---|---|
//! | `INDEX.md` | one row per name: kind, organisation, description, the family and letter column |
//! | `families/<prefix>.md` | the title (`# cml: mail`), the organisation, the letter table (letter, name, meaning) |
//! | `families/NIX.md` | the same for a family whose names all start with its prefix (`# nix*: ...`) |
//! | `families/LIBRARIES.md` | the purpose headings of the libraries that belong to no letter family |
//!
//! The row format is the one the registry's own drift check reads (cells split by ` | `); this
//! parser never writes the registry and never invents a family.
use super::model::Repository;
use std::collections::BTreeMap;

/// The registry files as text.
#[derive(Debug, Clone, Default)]
pub struct Files {
    pub index: String,
    /// `(file name, text)` of every file in `families/`.
    pub families: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    name: String,
    org: String,
    kind: String,
    prefix: Option<String>,
    letter: Option<char>,
    role: Option<String>,
}

/// A family: a prefix and the organisation that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Family {
    pub prefix: String,
    pub title: String,
    pub org: Option<String>,
    /// Every repository of the organisation starts with the prefix (`nix*`), instead of each name
    /// carrying its own row.
    pub by_prefix: bool,
}

/// Where the registry puts a repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Placement {
    pub family: Option<String>,
    pub letter: Option<char>,
    /// What the letter means in the family's table.
    pub meaning: Option<String>,
    /// What the registry calls the repository's role in the family (`deployer`).
    pub role: Option<String>,
    /// The purpose heading of a library that belongs to no letter family.
    pub purpose: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Registry {
    rows: BTreeMap<String, Vec<Row>>,
    families: BTreeMap<String, Family>,
    /// Piece name (`cmlf`) to the meaning its family table gives.
    meanings: BTreeMap<String, String>,
    purposes: BTreeMap<(String, String), String>,
}

fn cells(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split(" | ")
        .map(|c| c.trim().to_owned())
        .collect()
}

fn unquote(cell: &str) -> &str {
    cell.trim().trim_matches('`')
}

fn first_quoted(cell: &str) -> Option<&str> {
    let start = cell.find('`')? + 1;
    let end = cell[start..].find('`')? + start;
    Some(&cell[start..end])
}

impl Registry {
    pub fn parse(files: &Files) -> Registry {
        let mut registry = Registry::default();
        for line in files.index.lines() {
            if !line.starts_with("| ") || line.starts_with("| name") || line.starts_with("|---") {
                continue;
            }
            let c = cells(line);
            if c.len() < 7 {
                continue;
            }
            let name = unquote(&c[0]).to_owned();
            let org = c[2].split(' ').next().unwrap_or("-").to_owned();
            let mut words = c[4].split([' ', ',']).filter(|w| !w.is_empty());
            let prefix = words.next().filter(|w| *w != "-").map(str::to_owned);
            let rest: Vec<&str> = words.collect();
            let letter = match rest.as_slice() {
                [one] if one.len() == 1 && one.chars().all(|ch| ch.is_ascii_lowercase()) => {
                    one.chars().next()
                }
                _ => None,
            };
            let role = c[4]
                .split_once('(')
                .map(|(_, r)| r.trim_end_matches(')').trim().to_owned())
                .filter(|r| !r.is_empty());
            registry.rows.entry(name.clone()).or_default().push(Row {
                name,
                org,
                kind: c[1].clone(),
                prefix,
                letter,
                role,
            });
        }
        for (file, text) in &files.families {
            if file == "LIBRARIES.md" {
                registry.purposes = parse_purposes(text);
            } else if file.ends_with(".md") {
                registry.add_family(text);
            }
        }
        registry
    }

    fn add_family(&mut self, text: &str) {
        let Some(heading) = text.lines().find_map(|l| l.strip_prefix("# ")) else {
            return;
        };
        let Some((head, title)) = heading.split_once(": ") else {
            return;
        };
        let by_prefix = head.ends_with('*');
        let prefix = head.trim_end_matches('*').to_owned();
        if prefix.is_empty()
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            return;
        }
        let org = text
            .lines()
            .find_map(|l| l.strip_prefix("| Organisation | ").and_then(first_quoted))
            .or_else(|| {
                text.lines()
                    .find_map(|l| l.find("organisation `").and_then(|i| first_quoted(&l[i..])))
            })
            .map(str::to_owned);
        for line in text.lines().filter(|l| l.starts_with("| ")) {
            let c = cells(line);
            if c.len() >= 3 && c[0].len() == 1 && c[1].starts_with('`') {
                self.meanings
                    .insert(unquote(&c[1]).to_owned(), c[2].clone());
            }
        }
        self.families.insert(
            prefix.clone(),
            Family {
                prefix,
                title: title.trim().to_owned(),
                org,
                by_prefix,
            },
        );
    }

    pub fn family(&self, prefix: &str) -> Option<&Family> {
        self.families.get(prefix)
    }

    /// The family an organisation holds, when the registry names one.
    pub fn family_of_org(&self, org: &str) -> Option<&Family> {
        let mut held = self
            .families
            .values()
            .filter(|f| f.org.as_deref() == Some(org));
        let first = held.next()?;
        // The organisation of several families (a product line) has no single family.
        held.next().is_none().then_some(first)
    }

    fn row(&self, repo: &Repository) -> Option<&Row> {
        let rows = self.rows.get(&repo.name)?;
        match rows.as_slice() {
            [one] => Some(one),
            many => many
                .iter()
                .find(|r| r.org == repo.org && r.kind != "organisation"),
        }
    }

    /// Where the registry puts `repo`.
    pub fn place(&self, repo: &Repository) -> Placement {
        let mut placement = Placement::default();
        if let Some(row) = self.row(repo) {
            if row.prefix.is_some() && row.kind != "family prefix" && row.kind != "organisation" {
                placement.family = row.prefix.clone();
                placement.letter = row.letter;
                placement.role = row.role.clone();
                placement.meaning = self.meanings.get(&row.name).cloned();
            }
        }
        if placement.family.is_none() {
            if let Some(family) = self.families.values().find(|f| {
                f.by_prefix
                    && f.org.as_deref() == Some(&repo.org)
                    && repo.name.starts_with(&f.prefix)
            }) {
                placement.family = Some(family.prefix.clone());
            }
        }
        if placement.family.is_none() {
            placement.purpose = self
                .purposes
                .get(&(repo.org.clone(), repo.name.clone()))
                .cloned();
        }
        placement
    }
}

/// The words of a heading that name the purpose: a parenthesis after them (names of pieces, a
/// date, a remark) is the registry's own note and is not carried into any output.
fn purpose_words(heading: &str) -> &str {
    heading.split(" (").next().unwrap_or(heading).trim()
}

/// `## Heading` and the `- \`name\` (organisation ...)` lines below it.
fn parse_purposes(text: &str) -> BTreeMap<(String, String), String> {
    let mut out = BTreeMap::new();
    let mut heading: Option<String> = None;
    for line in text.lines() {
        if let Some(h) = line.strip_prefix("## ") {
            heading = Some(purpose_words(h).to_owned());
        } else if let (Some(h), Some(rest)) = (&heading, line.strip_prefix("- `")) {
            let Some((name, tail)) = rest.split_once('`') else {
                continue;
            };
            let org = tail
                .trim_start()
                .strip_prefix('(')
                .and_then(|t| t.split([',', ')', ' ']).next())
                .unwrap_or("");
            if !org.is_empty() {
                out.insert((org.to_owned(), name.to_owned()), h.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = "\
| name | kind | org | what it is | family and letter | state | source |
|---|---|---|---|---|---|---|
| `cml` | family prefix | corbet-mail | mail: routing | cml | settled | f |
| `cmlf` | family piece | corbet-mail | mail: filter. Spam rules. | cml f | settled | forge |
| `nixmail-corbet-ch` | packaging | corbet-nix | mail stack | cml (deployer) | exists | forge |
| `nixplain-corbet-ch` | packaging | corbet-nix | plain | - | exists | forge |
| `cqlt` | library | corbet-cid (archived) | quality | - | exists | forge |
| `cqlt` | library | corbet-libre | quality | - | exists | forge |
| `corbet-mail` | organisation | - | Mail | cml | exists | forge |
";

    fn files() -> Files {
        Files {
            index: INDEX.to_owned(),
            families: vec![
                (
                    "cml.md".to_owned(),
                    "# cml: mail\n\n| | |\n|---|---|\n| Organisation | `corbet-mail` (forge) |\n\n| letter | name | meaning | state | forge |\n|---|---|---|---|---|\n| f | `cmlf` | filter: spam rules as data | settled | has content |\n".to_owned(),
                ),
                (
                    "NIX.md".to_owned(),
                    "# nix*: the deployers\n\nThe `nix*` repositories of the organisation `corbet-nix`: one deployer per subject.\n".to_owned(),
                ),
                (
                    "LIBRARIES.md".to_owned(),
                    "# Libraries\n\n## Forges and CI\n\n- `cqlt` (corbet-cid) (archived): quality\n- `cqlt` (corbet-libre): quality\n- `cfrg` (corbet-cid, new): forge\n\n## Locale (dates, a remark)\n\n- `cdate` (corbet-libre): dates\n".to_owned(),
                ),
            ],
        }
    }

    fn repo(org: &str, name: &str) -> Repository {
        Repository::example(org, name)
    }

    #[test]
    fn a_piece_of_a_family_carries_its_letter_and_the_meaning_of_the_table() {
        let registry = Registry::parse(&files());
        let p = registry.place(&repo("corbet-mail", "cmlf"));
        assert_eq!(p.family.as_deref(), Some("cml"));
        assert_eq!(p.letter, Some('f'));
        assert_eq!(p.meaning.as_deref(), Some("filter: spam rules as data"));
        assert_eq!(p.purpose, None);
    }

    #[test]
    fn a_deployer_keeps_the_role_the_registry_gives_it() {
        let registry = Registry::parse(&files());
        let p = registry.place(&repo("corbet-nix", "nixmail-corbet-ch"));
        assert_eq!(
            (p.family.as_deref(), p.letter, p.role.as_deref()),
            (Some("cml"), None, Some("deployer"))
        );
    }

    #[test]
    fn the_name_prefix_of_an_organisation_family_is_a_rule() {
        let registry = Registry::parse(&files());
        let p = registry.place(&repo("corbet-nix", "nixplain-corbet-ch"));
        assert_eq!(p.family.as_deref(), Some("nix"));
        let other = registry.place(&repo("corbet-nix", "somethingelse"));
        assert_eq!(other.family, None);
        assert_eq!(
            registry
                .family_of_org("corbet-nix")
                .map(|f| f.title.as_str()),
            Some("the deployers")
        );
        assert_eq!(
            registry
                .family_of_org("corbet-mail")
                .map(|f| f.prefix.as_str()),
            Some("cml")
        );
        assert!(registry.family_of_org("corbet-libre").is_none());
    }

    #[test]
    fn a_library_has_the_purpose_of_its_heading_and_a_name_in_two_organisations_keeps_both() {
        let registry = Registry::parse(&files());
        let live = registry.place(&repo("corbet-libre", "cqlt"));
        assert_eq!(live.purpose.as_deref(), Some("Forges and CI"));
        assert_eq!(
            registry
                .place(&repo("corbet-cid", "cqlt"))
                .purpose
                .as_deref(),
            Some("Forges and CI")
        );
        assert_eq!(
            registry
                .place(&repo("corbet-libre", "cdate"))
                .purpose
                .as_deref(),
            Some("Locale")
        );
        assert_eq!(
            registry
                .place(&repo("corbet-cid", "cfrg"))
                .purpose
                .as_deref(),
            Some("Forges and CI")
        );
        assert_eq!(
            registry.place(&repo("corbet-libre", "unknown")),
            Placement::default()
        );
    }

    #[test]
    fn the_family_prefix_row_and_the_organisation_row_place_nothing() {
        let registry = Registry::parse(&files());
        assert_eq!(registry.place(&repo("corbet-mail", "cml")).family, None);
    }
}
