use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use clap::Parser;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Parser)]
#[command(version)]
struct Args {
    path: Option<PathBuf>,

    #[arg(long, default_value = "10")]
    max_depth: usize,

    #[arg(long)]
    format: Option<Format>,
}

#[derive(clap::ValueEnum, Clone)]
enum Format {
    Terminal,
    Markdown,
    Json,
}

fn main() {
    let args = Args::parse();
    let root = args
        .path
        .unwrap_or_else(|| std::env::current_dir().unwrap());

    let mut entries: Vec<(String, String, semver::Version)> = Vec::new();
    let mut seen = HashSet::new();
    let mut projects_found: HashSet<String> = HashSet::new();

    for lockfile in discover(&root, args.max_depth) {
        let Ok(contents) = fs::read_to_string(&lockfile) else {
            eprintln!("failed to read {}", lockfile.display());
            continue;
        };

        let fname = lockfile.file_name().and_then(|n| n.to_str()).unwrap_or("");

        match fname {
            "package-lock.json" => parse_npm(&lockfile, &contents, &mut entries, &mut seen, &mut projects_found),
            "pnpm-lock.yaml" => parse_pnpm(&lockfile, &contents, &mut entries, &mut seen, &mut projects_found),
            _ => continue,
        }
    }

    if projects_found.is_empty() {
        eprintln!("no package-lock.json or pnpm-lock.yaml files found");
        return;
    }

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into();

    let latest: HashMap<&str, semver::Version> = seen
        .par_iter()
        .filter_map(|pkg| {
            let url = format!("https://registry.npmjs.org/{}", pkg);
            let Ok(mut resp) = agent.get(&url).call() else {
                eprintln!("  {} (failed to fetch from npm)", pkg);
                return None;
            };
            let Ok(body) = resp.body_mut().read_json::<NpmResponse>() else {
                eprintln!("  {} (failed to parse npm response)", pkg);
                return None;
            };
            let v = semver::Version::parse(&body.dist_tags.latest).ok()?;
            Some((pkg.as_str(), v))
        })
        .collect();

    let results = collect_results(&entries, &latest, &projects_found);

    match args.format.unwrap_or(Format::Terminal) {
        Format::Terminal => print_terminal(&results),
        Format::Markdown => print_markdown(&results),
        Format::Json => print_json(&results),
    }
}

fn parse_npm(
    lockfile: &Path,
    contents: &str,
    entries: &mut Vec<(String, String, semver::Version)>,
    seen: &mut HashSet<String>,
    projects_found: &mut HashSet<String>,
) {
    let Ok(pkg_lock) = serde_json::from_str::<PackageLock>(&contents) else {
        eprintln!("failed to parse {}", lockfile.display());
        return;
    };

    let project = pkg_lock
        .packages
        .get("")
        .and_then(|e| match e {
            PackageEntry::Root(r) => Some(r.name.clone()),
            _ => None,
        })
        .unwrap_or_else(|| lockfile.parent().unwrap_or(lockfile).display().to_string());
    projects_found.insert(project.clone());

    for (key, entry) in &pkg_lock.packages {
        let Some(pkg_name) = package_name(key) else {
            continue;
        };
        let version_str = match entry {
            PackageEntry::Root(_) => continue,
            PackageEntry::Dependency(d) => &d.version,
        };
        let Ok(installed) = semver::Version::parse(version_str) else {
            continue;
        };
        seen.insert(pkg_name.to_string());
        entries.push((project.clone(), pkg_name.to_string(), installed));
    }
}

fn parse_pnpm(
    lockfile: &Path,
    contents: &str,
    entries: &mut Vec<(String, String, semver::Version)>,
    seen: &mut HashSet<String>,
    projects_found: &mut HashSet<String>,
) {
    let Ok(pkg_lock) = serde_yaml::from_str::<PnpmLockfile>(contents) else {
        eprintln!("failed to parse {}", lockfile.display());
        return;
    };

    let project = lockfile
        .parent()
        .unwrap_or(lockfile)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pnpm-project")
        .to_string();
    projects_found.insert(project.clone());

    let Some(packages) = &pkg_lock.packages else { return };

    for key in packages.keys() {
        let Some((name, version_str)) = pnpm_package_name_and_version(key) else {
            continue;
        };
        let Ok(installed) = semver::Version::parse(&version_str) else {
            continue;
        };
        seen.insert(name.clone());
        entries.push((project.clone(), name, installed));
    }
}

fn collect_results(
    entries: &[(String, String, semver::Version)],
    latest: &HashMap<&str, semver::Version>,
    projects_found: &HashSet<String>,
) -> HashMap<String, Vec<Upgrade>> {
    let mut map: HashMap<String, Vec<Upgrade>> = projects_found
        .iter()
        .map(|p| (p.clone(), Vec::new()))
        .collect();

    for (project, name, installed) in entries {
        let Some(latest_ver) = latest.get(name.as_str()) else {
            continue;
        };
        if installed >= latest_ver {
            continue;
        }
        let kind = if installed.major != latest_ver.major {
            Kind::Major
        } else if installed.minor != latest_ver.minor {
            Kind::Minor
        } else {
            Kind::Patch
        };

        map.entry(project.clone()).or_default().push(Upgrade {
            name: name.clone(),
            current: installed.to_string(),
            latest: latest_ver.to_string(),
            kind,
        });
    }

    map
}

#[derive(Serialize)]
struct Upgrade {
    name: String,
    current: String,
    latest: String,
    kind: Kind,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Major,
    Minor,
    Patch,
}

fn print_terminal(results: &HashMap<String, Vec<Upgrade>>) {
    let mut projects: Vec<&String> = results.keys().collect();
    projects.sort();
    for project in projects {
        let deps = &results[project];
        println!("{}", project);

        if deps.is_empty() {
            println!("  \x1b[2mall up to date\x1b[0m\n");
            continue;
        }

        for dep in deps {
            let color = match dep.kind {
                Kind::Major => "\x1b[31m",
                Kind::Minor => "\x1b[34m",
                Kind::Patch => "\x1b[32m",
            };
            let kind_str = match dep.kind {
                Kind::Major => "major",
                Kind::Minor => "minor",
                Kind::Patch => "patch",
            };
            println!(
                "  {}{} `{}` -> `{}` ({})\x1b[0m",
                dep.name, color, dep.current, dep.latest, kind_str
            );
        }
        println!();
    }
}

fn print_markdown(results: &HashMap<String, Vec<Upgrade>>) {
    let mut projects: Vec<&String> = results.keys().collect();
    projects.sort();
    for project in projects {
        let deps = &results[project];
        println!("**{}**\n", project);

        if deps.is_empty() {
            println!("  All dependencies up to date\n");
            continue;
        }

        for dep in deps {
            let kind_str = match dep.kind {
                Kind::Major => "major",
                Kind::Minor => "minor",
                Kind::Patch => "patch",
            };
            println!(
                "- {} `{}` -> `{}` ({})",
                dep.name, dep.current, dep.latest, kind_str
            );
        }
        println!();
    }
}

fn print_json(results: &HashMap<String, Vec<Upgrade>>) {
    let output: Vec<serde_json::Value> = results
        .iter()
        .map(|(project, deps)| {
            serde_json::json!({
                "project": project,
                "outdated": deps,
            })
        })
        .collect();

    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({ "projects": output })).unwrap()
    );
}

#[derive(Deserialize)]
struct NpmResponse {
    #[serde(rename = "dist-tags")]
    dist_tags: DistTags,
}

#[derive(Deserialize)]
struct DistTags {
    latest: String,
}

fn package_name(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("node_modules/")?;
    if let Some(idx) = rest.rfind("/node_modules/") {
        Some(&rest[idx + "/node_modules/".len()..])
    } else {
        Some(rest)
    }
}

fn pnpm_package_name_and_version(key: &str) -> Option<(String, String)> {
    let key = key.strip_prefix('/')?;

    let (name, version) = if let Some(scoped_path) = key.strip_prefix('@') {
        // @scope/name@version
        let slash = scoped_path.find('/')?;
        let name = format!("@{}/{}", &scoped_path[..slash], &scoped_path[slash + 1..].split('@').next()?);
        let version = scoped_path[slash + 1..].split('@').nth(1)?;
        (name, version)
    } else {
        let at = key.find('@')?;
        let name = key[..at].to_string();
        let version = &key[at + 1..];
        (name, version)
    };

    // strip peer dep suffix
    let version = version.split('_').next().unwrap_or(version).to_string();
    Some((name, version))
}

fn discover(root: &PathBuf, max_depth: usize) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut stack = vec![(root.clone(), 0)];
    let targets = ["package-lock.json", "pnpm-lock.yaml"];

    while let Some((dir, depth)) = stack.pop() {
        if depth > max_depth {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "node_modules" || name.starts_with('.') {
                    continue;
                }
                stack.push((path, depth + 1));
            } else if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
                if targets.contains(&fname) {
                    results.push(path);
                }
            }
        }
    }
    results
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackageLock {
    name: String,
    version: String,
    lockfile_version: u8,
    #[serde(default)]
    requires: serde_json::Value,
    packages: HashMap<String, PackageEntry>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(untagged)]
enum PackageEntry {
    Root(RootPackage),
    Dependency(DependencyPackage),
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct RootPackage {
    name: String,
    version: String,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    dependencies: Option<HashMap<String, String>>,
    #[serde(default)]
    dev_dependencies: Option<HashMap<String, String>>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct DependencyPackage {
    version: String,
    resolved: String,
    integrity: String,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    dependencies: Option<HashMap<String, String>>,
    #[serde(default)]
    dev_dependencies: Option<HashMap<String, String>>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct PnpmLockfile {
    #[serde(rename = "lockfileVersion")]
    lockfile_version: Option<String>,
    importers: HashMap<String, PnpmImporter>,
    packages: Option<HashMap<String, PnpmPackage>>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct PnpmImporter {
    #[serde(default)]
    dependencies: Option<HashMap<String, PnpmDepValue>>,
    #[serde(default)]
    dev_dependencies: Option<HashMap<String, PnpmDepValue>>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(untagged)]
enum PnpmDepValue {
    Bare(String),
    Full { specifier: String, version: String },
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct PnpmPackage {
    resolution: Option<serde_yaml::Value>,
    #[serde(default)]
    dev: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_npm_package_name_plain() {
        assert_eq!(package_name("node_modules/lodash"), Some("lodash"));
    }

    #[test]
    fn test_npm_package_name_scoped() {
        assert_eq!(
            package_name("node_modules/@babel/core"),
            Some("@babel/core")
        );
    }

    #[test]
    fn test_npm_package_name_nested() {
        assert_eq!(
            package_name("node_modules/foo/node_modules/bar"),
            Some("bar")
        );
    }

    #[test]
    fn test_npm_package_name_root() {
        assert_eq!(package_name(""), None);
    }

    #[test]
    fn test_npm_package_name_non_module() {
        assert_eq!(package_name("something-else"), None);
    }

    #[test]
    fn test_pnpm_package_name_plain() {
        assert_eq!(
            pnpm_package_name_and_version("/lodash@4.17.20"),
            Some(("lodash".into(), "4.17.20".into()))
        );
    }

    #[test]
    fn test_pnpm_package_name_scoped() {
        assert_eq!(
            pnpm_package_name_and_version("/@babel/core@7.24.0"),
            Some(("@babel/core".into(), "7.24.0".into()))
        );
    }

    #[test]
    fn test_pnpm_package_name_with_peer_suffix() {
        assert_eq!(
            pnpm_package_name_and_version("/lodash@4.17.20_react@18.0.0"),
            Some(("lodash".into(), "4.17.20".into()))
        );
    }

    #[test]
    fn test_pnpm_package_name_invalid() {
        assert_eq!(pnpm_package_name_and_version("no-leading-slash"), None);
    }

    #[test]
    fn test_parse_npm_lockfile() {
        let contents = r#"{
            "name": "test-pkg",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": { "name": "test-pkg", "version": "1.0.0" },
                "node_modules/lodash": {
                    "version": "4.17.20",
                    "resolved": "https://...",
                    "integrity": "sha512-..."
                }
            }
        }"#;

        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let mut projects = HashSet::new();

        parse_npm(Path::new("package-lock.json"), contents, &mut entries, &mut seen, &mut projects);

        assert_eq!(projects.len(), 1);
        assert!(projects.contains("test-pkg"));
        assert_eq!(seen.len(), 1);
        assert!(seen.contains("lodash"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].2, semver::Version::new(4, 17, 20));
    }

    #[test]
    fn test_parse_pnpm_lockfile() {
        let contents = r#"
lockfileVersion: '6.0'
importers:
  .:
    dependencies:
      lodash:
        specifier: ^4.17.0
        version: 4.17.20
packages:
  /lodash@4.17.20:
    resolution:
      integrity: sha512-abc
    dev: false
"#;

        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let mut projects = HashSet::new();

        parse_pnpm(Path::new("test/pnpm/pnpm-lock.yaml"), contents, &mut entries, &mut seen, &mut projects);

        assert_eq!(projects.len(), 1);
        assert_eq!(seen.len(), 1);
        assert!(seen.contains("lodash"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].2, semver::Version::new(4, 17, 20));
    }

    #[test]
    fn test_discover_finds_both() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let found = discover(&dir, 3);
        let fnames: Vec<String> = found
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(|s| s.to_string()))
            .collect();
        assert!(fnames.contains(&"package-lock.json".to_string()));
        assert!(fnames.contains(&"pnpm-lock.yaml".to_string()));
    }

    #[test]
    fn test_collect_results_groups_by_project() {
        let mut projects = HashSet::new();
        projects.insert("proj-a".into());
        projects.insert("proj-b".into());

        let entries = vec![
            ("proj-a".into(), "lodash".into(), semver::Version::new(4, 17, 20)),
            ("proj-a".into(), "express".into(), semver::Version::new(4, 19, 0)),
            ("proj-b".into(), "lodash".into(), semver::Version::new(4, 17, 21)),
        ];

        let mut latest: HashMap<&str, semver::Version> = HashMap::new();
        latest.insert("lodash", semver::Version::new(4, 17, 21));
        latest.insert("express", semver::Version::new(5, 0, 0));

        let results = collect_results(&entries, &latest, &projects);

        assert_eq!(results.len(), 2);

        let a = results.get("proj-a").unwrap();
        assert_eq!(a.len(), 2);

        let b = results.get("proj-b").unwrap();
        assert_eq!(b.len(), 0); // lodash 4.17.21 is latest
    }
}
