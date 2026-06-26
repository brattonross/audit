use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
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
        let Ok(pkg_lock) = serde_json::from_str::<PackageLock>(&contents) else {
            eprintln!("failed to parse {}", lockfile.display());
            continue;
        };

        let project = pkg_lock
            .packages
            .get("")
            .and_then(|e| match e {
                PackageEntry::Root(r) => Some(r.name.clone()),
                _ => None,
            })
            .unwrap_or_else(|| {
                lockfile
                    .parent()
                    .unwrap_or(&lockfile)
                    .display()
                    .to_string()
            });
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

    if projects_found.is_empty() {
        eprintln!("no package-lock.json files found");
        return;
    }

    let results = collect_results(&entries, &latest, &projects_found);

    match args.format.unwrap_or(Format::Terminal) {
        Format::Terminal => print_terminal(&results),
        Format::Markdown => print_markdown(&results),
        Format::Json => print_json(&results),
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

        map.entry(project.clone())
            .or_default()
            .push(Upgrade {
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

fn discover(root: &PathBuf, max_depth: usize) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut stack = vec![(root.clone(), 0)];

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
            } else if path.file_name().and_then(|n| n.to_str()) == Some("package-lock.json") {
                results.push(path);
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
