//! Projects: a product area owned as a whole, read from
//! `<config_dir>/projects/<name>.toml`. A project spans repos and services.
//! The files are the record. Keel reads them again each time it needs them,
//! so an edit takes effect without a restart.
//!
//! A card with no tag, an explicitly cleared tag, or the tag `quick` belongs
//! to the built-in `quick` project: ops asks and small tasks.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::config::{parse_scalar, strip_comment};
use crate::db::{Error, Result};

/// The catch-all project. It has no file.
pub const QUICK: &str = "quick";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Project {
    pub name: String,
    pub title: String,
    pub description: String,
    pub owners: Vec<String>,
    /// Expanded. A card whose repo is one of these, or inside one, matches.
    pub repos: Vec<PathBuf>,
    /// Lowercase. Matched as whole words in a card's title and body.
    pub keywords: Vec<String>,
    pub runbooks: Vec<String>,
    pub components: Vec<Component>,
    pub path: PathBuf,
}

/// One running piece of the project. `source` names the observability plugin
/// that can find it. Keys Keel does not know are kept for that plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Component {
    pub name: String,
    pub role: String,
    pub source: String,
    pub service: String,
    pub envs: Vec<String>,
    pub notes: String,
    pub params: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default)]
pub struct Loaded {
    pub projects: Vec<Project>,
    /// A file that did not parse. It is skipped, never fatal to the daemon.
    pub errors: Vec<(PathBuf, String)>,
}

impl Loaded {
    pub fn get(&self, name: &str) -> Option<&Project> {
        self.projects.iter().find(|project| project.name == name)
    }
}

pub fn dir(config_dir: &Path) -> PathBuf {
    config_dir.join("projects")
}

/// Every `*.toml` under the projects dir, sorted by name. A missing dir is no projects.
pub fn load_all(config_dir: &Path) -> Loaded {
    let mut loaded = Loaded::default();
    let entries = match fs::read_dir(dir(config_dir)) {
        Ok(entries) => entries,
        Err(_) => return loaded,
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    paths.sort();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    for path in paths {
        let stem = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        let parsed = fs::read_to_string(&path)
            .map_err(Error::from)
            .and_then(|text| parse(&stem, &text, home.as_deref()));
        match parsed {
            Ok(mut project) => {
                project.path = path;
                loaded.projects.push(project);
            }
            Err(err) => loaded.errors.push((path, err.to_string())),
        }
    }
    loaded
}

/// One manifest. `name` is the file stem.
pub fn parse(name: &str, text: &str, home: Option<&Path>) -> Result<Project> {
    let normalized = crate::state::normalize_project(name)?
        .ok_or_else(|| Error::Invalid("project file needs a name".into()))?;
    if normalized != name {
        return Err(Error::Invalid(format!(
            "file name {name} must be lowercase letters, digits, '-' or '_'"
        )));
    }
    if name == QUICK {
        return Err(Error::Invalid("quick is built in and has no file".into()));
    }
    let mut project = Project {
        name: name.to_string(),
        ..Project::default()
    };
    let mut current: Option<Component> = None;
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let at = |msg: String| Error::Invalid(format!("line {line_no}: {msg}"));
        if line.starts_with('[') {
            let inner = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
                .ok_or_else(|| at("bad section".into()))?
                .trim();
            let Some(component) = inner.strip_prefix("component.") else {
                return Err(at(format!("unknown section [{inner}]")));
            };
            if component.is_empty()
                || !component
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
            {
                return Err(at(format!("bad component name {component:?}")));
            }
            if project.components.iter().any(|known| known.name == component)
                || current.as_ref().is_some_and(|known| known.name == component)
            {
                return Err(at(format!("component {component} appears twice")));
            }
            if let Some(done) = current.take() {
                project.components.push(done);
            }
            current = Some(Component {
                name: component.to_string(),
                ..Component::default()
            });
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| at("expected key = value".into()))?;
        let key = key.trim();
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            return Err(at("bad key".into()));
        }
        let value = parse_scalar(value.trim()).map_err(|err| at(err.to_string()))?;
        match current.as_mut() {
            None => match key {
                "title" => project.title = value,
                "description" => project.description = value,
                "owners" => project.owners = list(&value),
                "repos" => {
                    project.repos = list(&value)
                        .iter()
                        .map(|repo| expand(repo, home))
                        .collect()
                }
                "keywords" => {
                    project.keywords = list(&value)
                        .into_iter()
                        .map(|word| word.to_lowercase())
                        .collect()
                }
                "runbooks" => project.runbooks = list(&value),
                other => return Err(at(format!("unknown key {other}"))),
            },
            Some(component) => match key {
                "role" => component.role = value,
                "source" => component.source = value,
                "service" => component.service = value,
                "envs" => {
                    component.envs = list(&value)
                        .into_iter()
                        .map(|env| env.to_lowercase())
                        .collect()
                }
                "notes" => component.notes = value,
                other => {
                    component.params.insert(other.to_string(), value);
                }
            },
        }
    }
    if let Some(done) = current.take() {
        project.components.push(done);
    }
    if project.title.is_empty() {
        project.title = name.to_string();
    }
    Ok(project)
}

fn list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn expand(path: &str, home: Option<&Path>) -> PathBuf {
    let raw = match (path.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ if path == "~" && home.is_some() => home.unwrap().to_path_buf(),
        _ => PathBuf::from(path),
    };
    clean(&raw)
}

/// Canonical when the path exists, so `a/../b` and a symlinked checkout compare equal.
fn clean(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// What classification reads from a card.
pub struct CardFacts<'a> {
    pub kind: &'a str,
    pub repo: Option<&'a str>,
    pub title: &'a str,
    pub body: &'a str,
}

/// The one project a card belongs to, or `None` when nothing matches or two tie.
/// A repo match scores 10, a keyword in the title 2, a keyword only in the body 1.
/// A card needs a repo match or a title keyword: body mentions alone only break
/// ties. Ops cards stay in `quick`.
pub fn classify(projects: &[Project], card: &CardFacts) -> Option<String> {
    if card.kind == "ops" {
        return None;
    }
    let repo = card
        .repo
        .map(str::trim)
        .filter(|repo| !repo.is_empty())
        .map(|repo| clean(Path::new(repo)));
    let title = card.title.to_lowercase();
    let body = card.body.to_lowercase();
    let mut best: Option<(u32, &str)> = None;
    let mut tied = false;
    for project in projects {
        let mut score = 0;
        let mut strong = false;
        if let Some(repo) = repo.as_ref() {
            if project.repos.iter().any(|known| repo.starts_with(known)) {
                score += 10;
                strong = true;
            }
        }
        for word in &project.keywords {
            if has_word(&title, word) {
                score += 2;
                strong = true;
            } else if has_word(&body, word) {
                score += 1;
            }
        }
        if !strong {
            continue;
        }
        match best {
            Some((top, _)) if score < top => {}
            Some((top, _)) if score == top => tied = true,
            _ => {
                best = Some((score, project.name.as_str()));
                tied = false;
            }
        }
    }
    if tied {
        return None;
    }
    best.map(|(_, name)| name.to_string())
}

/// `word` appears with no letter or digit right before or after it.
fn has_word(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(found) = text[start..].find(word) {
        let at = start + found;
        let end = at + word.len();
        let before = text[..at].chars().next_back();
        let after = text[end..].chars().next();
        let edge = |ch: Option<char>| ch.map_or(true, |ch| !ch.is_alphanumeric());
        if edge(before) && edge(after) {
            return true;
        }
        start = at + text[at..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// `quick` holds untagged cards, cleared tags, and the tag itself.
pub fn is_quick(tag: Option<&str>) -> bool {
    match tag {
        None => true,
        Some(tag) => tag.is_empty() || tag == QUICK,
    }
}

pub fn component_json(component: &Component) -> Value {
    json!({
        "name": component.name,
        "role": component.role,
        "source": component.source,
        "service": component.service,
        "envs": component.envs,
        "notes": component.notes,
        "params": component.params,
    })
}

pub fn project_json(project: &Project) -> Value {
    json!({
        "name": project.name,
        "title": project.title,
        "description": project.description,
        "owners": project.owners,
        "repos": project.repos.iter().map(|repo| repo.display().to_string()).collect::<Vec<_>>(),
        "keywords": project.keywords,
        "runbooks": project.runbooks,
        "components": project.components.iter().map(component_json).collect::<Vec<_>>(),
        "file": project.path.display().to_string(),
    })
}

/// What `keel project check` reports for one file. Plugins resolve components later.
pub fn check(project: &Project) -> Vec<String> {
    let mut problems = Vec::new();
    if project.repos.is_empty() && project.keywords.is_empty() {
        problems.push("no repos and no keywords: no card will be tagged on its own".into());
    }
    for repo in &project.repos {
        if !repo.join(".git").exists() {
            problems.push(format!("repo {} is not a git checkout", repo.display()));
        }
    }
    for component in &project.components {
        if component.service.is_empty() {
            problems.push(format!("component {} has no service", component.name));
        }
        if component.source.is_empty() {
            problems.push(format!("component {} has no source", component.name));
        }
        if component.envs.is_empty() {
            problems.push(format!("component {} lists no envs", component.name));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    const PILOT: &str = r#"
title = "Homepage event bus"
description = "Wallet, card and credit events reach the homepage"
owners = "timur"
repos = "~/code/plutus, ~/code/iris"
keywords = "homepage, event bus, iris"   # comment

[component.iris-backend]
role = "event bus"
source = "inframind"
service = "iris-backend"
envs = "UAT, sim, prod"
stream = "iris_backend"

[component.plutus-backend]
source = "inframind"
service = "plutus-backend"
envs = "uat"
"#;

    fn pilot() -> Project {
        parse("homepage-event-bus", PILOT, Some(Path::new("/h"))).unwrap()
    }

    #[test]
    fn a_manifest_reads_lists_components_and_plugin_keys() {
        let project = pilot();
        assert_eq!(project.title, "Homepage event bus");
        assert_eq!(project.owners, ["timur"]);
        assert_eq!(project.repos, [PathBuf::from("/h/code/plutus"), PathBuf::from("/h/code/iris")]);
        assert_eq!(project.keywords, ["homepage", "event bus", "iris"]);
        assert_eq!(project.components.len(), 2);
        let iris = &project.components[0];
        assert_eq!(iris.envs, ["uat", "sim", "prod"]);
        assert_eq!(iris.params.get("stream").map(String::as_str), Some("iris_backend"));
    }

    #[test]
    fn a_bad_manifest_names_the_line() {
        let err = parse("p", "title = \"x\"\nwho = \"me\"\n", None).unwrap_err();
        assert!(err.to_string().contains("line 2: unknown key who"), "{err}");
        let err = parse("p", "[monitor.lag]\n", None).unwrap_err();
        assert!(err.to_string().contains("unknown section"), "{err}");
        let err = parse("p", "[component.a]\n[component.a]\n", None).unwrap_err();
        assert!(err.to_string().contains("twice"), "{err}");
        assert!(parse("quick", "", None).is_err());
        assert!(parse("Upper", "", None).is_err());
    }

    #[test]
    fn a_repo_match_wins_and_a_tie_tags_nothing() {
        let mut salary = parse("my-salary", "repos = \"/h/code/plutus\"\nkeywords = \"salary\"\n", None).unwrap();
        let projects = vec![pilot(), salary.clone()];
        let card = |repo: Option<&'static str>, title: &'static str| CardFacts {
            kind: "code",
            repo,
            title,
            body: "",
        };
        // Both list plutus: the keyword breaks the tie.
        assert_eq!(
            classify(&projects, &card(Some("/h/code/plutus"), "salary advance limit")).as_deref(),
            Some("my-salary")
        );
        assert_eq!(classify(&projects, &card(Some("/h/code/plutus/sub"), "fix lint")), None);
        assert_eq!(
            classify(&projects, &card(Some("/h/code/iris"), "fix lint")).as_deref(),
            Some("homepage-event-bus")
        );
        assert_eq!(
            classify(&projects, &card(None, "Homepage balance late")).as_deref(),
            Some("homepage-event-bus")
        );
        // Body mentions alone are not enough, and "irish" is not "iris".
        let weak = CardFacts { kind: "code", repo: None, title: "x", body: "see iris on the homepage" };
        assert_eq!(classify(&projects, &weak), None);
        assert_eq!(classify(&projects, &card(None, "irish homepages")), None);
        let ops = CardFacts { kind: "ops", repo: Some("/h/code/iris"), title: "homepage", body: "" };
        assert_eq!(classify(&projects, &ops), None);
        salary.repos.clear();
        assert_eq!(classify(&[salary], &card(Some("/h/code/plutus"), "lint")), None);
    }

    #[test]
    fn quick_holds_untagged_cleared_and_quick_cards() {
        assert!(is_quick(None));
        assert!(is_quick(Some("")));
        assert!(is_quick(Some("quick")));
        assert!(!is_quick(Some("homepage-event-bus")));
    }
}
