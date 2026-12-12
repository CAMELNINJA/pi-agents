//! Where workflows come from: bundled `workflows/`, then `~/.pi/agent/workflows`, then
//! `<project>/.pi/workflows` (trusted projects only). Later sources override earlier ones
//! by workflow name, the same rule agents follow.

use super::def::{self, Workflow};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub name: String,
    pub description: String,
    pub when_to_use: Option<String>,
    pub inputs: Vec<InputInfo>,
    pub source: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct InputInfo {
    pub name: String,
    pub description: String,
    pub required: bool,
    pub default: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Broken {
    pub path: PathBuf,
    pub error: String,
}

pub fn search_dirs(
    bundled: Option<&Path>,
    user: &Path,
    project: Option<&Path>,
) -> Vec<(PathBuf, &'static str)> {
    let mut dirs = Vec::new();
    if let Some(b) = bundled {
        dirs.push((b.to_path_buf(), "bundled"));
    }
    dirs.push((user.to_path_buf(), "user"));
    if let Some(p) = project {
        dirs.push((p.join(".pi").join("workflows"), "project"));
    }
    dirs
}

fn is_yaml(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()),
        Some("yaml") | Some("yml")
    )
}

/// All workflows by name (later dirs win) plus files that failed to parse.
pub fn discover(dirs: &[(PathBuf, &str)]) -> (Vec<(Entry, Workflow)>, Vec<Broken>) {
    let mut by_name: BTreeMap<String, (Entry, Workflow)> = BTreeMap::new();
    let mut broken = Vec::new();
    for (dir, source) in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| is_yaml(p) && p.is_file())
            .collect();
        paths.sort();
        for path in paths {
            match def::load(&path) {
                Ok(wf) => {
                    let entry = Entry {
                        name: wf.name.clone(),
                        description: wf.description.clone(),
                        when_to_use: wf.when_to_use.clone(),
                        inputs: wf
                            .inputs
                            .iter()
                            .map(|(k, d)| InputInfo {
                                name: k.clone(),
                                description: d.description.clone(),
                                required: d.required && d.default.is_none(),
                                default: d.default.clone(),
                            })
                            .collect(),
                        source: source.to_string(),
                        path: path.clone(),
                    };
                    by_name.insert(wf.name.clone(), (entry, wf));
                }
                Err(e) => broken.push(Broken {
                    path,
                    error: format!("{e:#}"),
                }),
            }
        }
    }
    (by_name.into_values().collect(), broken)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, file: &str, name: &str, desc: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(file),
            format!("name: {name}\ndescription: {desc}\nsteps:\n  - id: a\n    run: echo\n"),
        )
        .unwrap();
    }

    #[test]
    fn bundled_workflows_are_valid() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let agents: Vec<String> = crate::agents::discover(&[(root.join("agents"), "bundled")])
            .into_iter()
            .map(|a| a.name)
            .collect();
        let (all, broken) = discover(&[(root.join("workflows"), "bundled")]);
        assert!(broken.is_empty(), "{broken:?}");
        assert!(all.len() >= 3);
        for (e, wf) in &all {
            wf.validate(&agents)
                .unwrap_or_else(|err| panic!("{}: {err:#}", e.path.display()));
        }
    }

    #[test]
    fn later_sources_override_and_broken_files_are_reported() {
        let t = tempfile::tempdir().unwrap();
        let bundled = t.path().join("b");
        let user = t.path().join("u");
        let project = t.path().join("p");
        write(&bundled, "review.yaml", "review", "bundled");
        write(&bundled, "other.yml", "other", "bundled other");
        write(&user, "review.yaml", "review", "user");
        write(
            &project.join(".pi/workflows"),
            "r.yaml",
            "review",
            "project",
        );
        std::fs::write(user.join("bad.yaml"), "name: [").unwrap();
        std::fs::write(user.join("notes.txt"), "ignored").unwrap();

        let (all, broken) = discover(&search_dirs(Some(&bundled), &user, Some(&project)));
        let review = all.iter().find(|(e, _)| e.name == "review").unwrap();
        assert_eq!(review.0.description, "project");
        assert_eq!(review.0.source, "project");
        assert!(all.iter().any(|(e, _)| e.name == "other"));
        assert_eq!(broken.len(), 1);

        // Untrusted project: its workflows are not searched.
        let (all, _) = discover(&search_dirs(Some(&bundled), &user, None));
        let review = all.iter().find(|(e, _)| e.name == "review").unwrap();
        assert_eq!(review.0.description, "user");
    }
}
