use std::{
    collections::{HashMap, HashSet},
    fs,
    io::IsTerminal,
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use clap::Parser;
use rayon::prelude::*;
use serde::{Deserialize, Serialize, de::IgnoredAny};

#[derive(Parser)]
#[command(
    version,
    about = "Audit npm/pnpm lockfiles for outdated dependencies",
    after_help = "EXIT CODES:
  0   All dependencies up to date
  2   Outdated dependencies found

EXAMPLES:
  audit                              Scan current directory tree
  audit --max-depth 3                Limit search depth
  audit --format json                JSON output (for piping to jq etc.)
  audit --format markdown > out.md   Write markdown report
  audit --fetch-concurrency 4        Limit npm registry requests
  audit --no-color                   Disable ANSI colors
  audit path/to/project              Scan a specific directory"
)]
struct Args {
    #[arg(help = "Directory to scan (default: current directory)")]
    path: Option<PathBuf>,

    #[arg(
        long,
        default_value = "10",
        help = "Maximum subdirectory depth to search"
    )]
    max_depth: usize,

    #[arg(
        short = 'f',
        long,
        value_enum,
        help = "Output format [default: terminal]"
    )]
    format: Option<Format>,

    #[arg(
        long,
        default_value = "8",
        help = "Maximum concurrent npm registry requests"
    )]
    fetch_concurrency: usize,

    #[arg(long, help = "Disable colored output (also respects NO_COLOR env var)")]
    no_color: bool,
}

#[derive(clap::ValueEnum, Clone, PartialEq)]
enum Format {
    Terminal,
    Markdown,
    Json,
}

struct LockedDep {
    project: String,
    package: String,
    version: semver::Version,
}

fn main() {
    let args = Args::parse();
    let root = args.path.unwrap_or_else(|| PathBuf::from("."));

    let (entries, projects) = parse_lockfiles(&root, args.max_depth);

    if projects.is_empty() {
        eprintln!("no package-lock.json or pnpm-lock.yaml files found");
        return;
    }

    let seen: HashSet<&str> = entries.iter().map(|e| e.package.as_str()).collect();
    let unique_pkgs: Vec<&str> = seen.into_iter().collect();

    let show_progress = unique_pkgs.len() > 3
        && args.format.as_ref().is_none_or(|f| *f == Format::Terminal)
        && std::io::stderr().is_terminal();

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(concat!("audit/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();

    let latest = fetch_latest(
        &agent,
        &unique_pkgs,
        show_progress,
        args.fetch_concurrency.max(1),
    );

    if show_progress {
        eprintln!();
    }

    let results = collect_results(&entries, &latest, &projects);
    let has_upgrades: bool = results.values().any(|d| !d.is_empty());
    let color = use_color(args.no_color);

    match args.format.unwrap_or(Format::Terminal) {
        Format::Terminal => print_terminal(&results, color),
        Format::Markdown => print_markdown(&results),
        Format::Json => print_json(&results),
    }

    if has_upgrades {
        process::exit(2);
    }
}

fn parse_lockfiles(root: &Path, max_depth: usize) -> (Vec<LockedDep>, HashSet<String>) {
    let mut entries = Vec::new();
    let mut projects = HashSet::new();

    for lockfile in discover(root, max_depth) {
        let contents = match fs::read_to_string(&lockfile) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("error: {}: {}", lockfile.display(), e);
                continue;
            }
        };

        let fname = lockfile.file_name().and_then(|n| n.to_str()).unwrap_or("");

        let result = match fname {
            "package-lock.json" => parse_npm(&lockfile, &contents, &mut entries, &mut projects),
            "pnpm-lock.yaml" => parse_pnpm(&lockfile, &contents, &mut entries, &mut projects),
            _ => continue,
        };

        if let Err(e) = result {
            eprintln!("error: {}: {}", lockfile.display(), e);
        }
    }

    (entries, projects)
}

fn parse_npm(
    lockfile: &Path,
    contents: &str,
    entries: &mut Vec<LockedDep>,
    projects_found: &mut HashSet<String>,
) -> Result<(), String> {
    let pkg_lock: PackageLock =
        serde_json::from_str(contents).map_err(|e| format!("invalid JSON: {}", e))?;

    let packages = pkg_lock
        .packages
        .as_ref()
        .ok_or_else(|| "lockfile v1 not supported (missing \"packages\" field)".to_string())?;

    let project = packages
        .get("")
        .and_then(|v| v.get("name"))
        .and_then(|n| n.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| lockfile_dir(lockfile).display().to_string());
    projects_found.insert(project.clone());

    for (key, value) in packages {
        if key.is_empty() {
            continue;
        }
        let Some(pkg_name) = package_name(key) else {
            continue;
        };
        let version_str = match value.get("version").and_then(|v| v.as_str()) {
            Some(v) => v,
            None => continue,
        };
        let installed = match semver::Version::parse(version_str) {
            Ok(v) => v,
            Err(_) => {
                eprintln!(
                    "warning: {}: non-semver version \"{}\", skipping",
                    pkg_name, version_str
                );
                continue;
            }
        };
        entries.push(LockedDep {
            project: project.clone(),
            package: pkg_name.to_string(),
            version: installed,
        });
    }

    Ok(())
}

fn parse_pnpm(
    lockfile: &Path,
    contents: &str,
    entries: &mut Vec<LockedDep>,
    projects_found: &mut HashSet<String>,
) -> Result<(), String> {
    let pkg_lock: PnpmLockfile =
        serde_yaml::from_str(contents).map_err(|e| format!("invalid YAML: {}", e))?;

    let project = project_name_for(lockfile);
    projects_found.insert(project.clone());

    let Some(packages) = &pkg_lock.packages else {
        return Ok(());
    };

    for key in packages.keys() {
        let Some((name, version_str)) = pnpm_package_name_and_version(key) else {
            continue;
        };
        let installed = match semver::Version::parse(&version_str) {
            Ok(v) => v,
            Err(_) => {
                eprintln!(
                    "warning: {}: non-semver version \"{}\", skipping",
                    name, version_str
                );
                continue;
            }
        };
        entries.push(LockedDep {
            project: project.clone(),
            package: name,
            version: installed,
        });
    }

    Ok(())
}

fn lockfile_dir(lockfile: &Path) -> &Path {
    lockfile.parent().unwrap_or(lockfile)
}

fn project_name_for(lockfile: &Path) -> String {
    let pkg_json = lockfile_dir(lockfile).join("package.json");
    if let Ok(contents) = fs::read_to_string(&pkg_json)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&contents)
        && let Some(name) = val.get("name").and_then(|n| n.as_str())
    {
        return name.to_string();
    }
    lockfile_dir(lockfile)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string()
}

fn collect_results(
    entries: &[LockedDep],
    latest: &HashMap<String, semver::Version>,
    projects: &HashSet<String>,
) -> HashMap<String, Vec<Upgrade>> {
    let mut map: HashMap<String, Vec<Upgrade>> = HashMap::new();
    for name in projects {
        map.entry(name.clone()).or_default();
    }

    for dep in entries {
        let Some(latest_ver) = latest.get(&dep.package) else {
            continue;
        };
        if dep.version >= *latest_ver {
            continue;
        }

        map.get_mut(&dep.project)
            .expect("pre-populated from projects set")
            .push(Upgrade {
                name: dep.package.clone(),
                current: dep.version.to_string(),
                latest: latest_ver.to_string(),
                kind: Kind::classify(&dep.version, latest_ver),
            });
    }

    map
}

#[derive(Clone, Serialize)]
struct Upgrade {
    name: String,
    current: String,
    latest: String,
    kind: Kind,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Major,
    Minor,
    Patch,
}

impl Kind {
    fn classify(installed: &semver::Version, latest: &semver::Version) -> Kind {
        if installed.major != latest.major {
            Kind::Major
        } else if installed.minor != latest.minor {
            Kind::Minor
        } else {
            Kind::Patch
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Kind::Major => "major",
            Kind::Minor => "minor",
            Kind::Patch => "patch",
        }
    }

    fn ansi_code(&self) -> &'static str {
        match self {
            Kind::Major => "\x1b[31m",
            Kind::Minor => "\x1b[34m",
            Kind::Patch => "\x1b[32m",
        }
    }
}

fn use_color(no_color_flag: bool) -> bool {
    !no_color_flag && std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
}

fn fetch_latest(
    agent: &ureq::Agent,
    unique_pkgs: &[&str],
    show_progress: bool,
    fetch_concurrency: usize,
) -> HashMap<String, semver::Version> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(fetch_concurrency)
        .build()
        .expect("failed to build fetch thread pool");

    let done = AtomicUsize::new(0);
    let total = unique_pkgs.len();

    pool.install(|| {
        unique_pkgs
            .par_iter()
            .filter_map(|pkg| {
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                if show_progress {
                    eprint!("\rfetching {} / {} ...", n, total);
                }
                let url = format!("https://registry.npmjs.org/{}", pkg);
                let mut resp = match agent.get(&url).header("Accept", "application/json").call() {
                    Ok(r) => r,
                    Err(ureq::Error::StatusCode(code)) => {
                        eprintln!(
                            "\nwarning: {}: HTTP {} ({})",
                            pkg,
                            code,
                            status_phrase(code)
                        );
                        return None;
                    }
                    Err(e) => {
                        eprintln!("\nwarning: {}: {}", pkg, e);
                        return None;
                    }
                };
                let body: NpmResponse = match resp.body_mut().read_json() {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("\nwarning: {}: invalid response: {}", pkg, e);
                        return None;
                    }
                };
                let v = semver::Version::parse(&body.dist_tags.latest).ok()?;
                Some((pkg.to_string(), v))
            })
            .collect()
    })
}

fn sorted_project_names(results: &HashMap<String, Vec<Upgrade>>) -> Vec<&String> {
    let mut names: Vec<&String> = results.keys().collect();
    names.sort();
    names
}

fn print_terminal(results: &HashMap<String, Vec<Upgrade>>, color: bool) {
    let (dim, reset) = if color {
        ("\x1b[2m", "\x1b[0m")
    } else {
        ("", "")
    };

    let (max_name, max_current, max_latest) = results
        .values()
        .flatten()
        .fold((0, 0, 0), |(n, c, l), d| {
            (n.max(d.name.len()), c.max(d.current.len()), l.max(d.latest.len()))
        });

    for project in sorted_project_names(results) {
        let deps = &results[project];
        println!("{}", project);

        if deps.is_empty() {
            println!("  {dim}all up to date{reset}\n");
            continue;
        }

        for dep in deps {
            let code = if color { dep.kind.ansi_code() } else { "" };
            println!(
                "  {name:<nw$}  {current:<cw$} -> {latest:<lw$}  {code}{kind}{reset}",
                name = dep.name,
                nw = max_name,
                current = dep.current,
                cw = max_current,
                latest = dep.latest,
                lw = max_latest,
                kind = dep.kind.label(),
                code = code,
                reset = reset,
            );
        }
        println!();
    }
}

fn print_markdown(results: &HashMap<String, Vec<Upgrade>>) {
    for project in sorted_project_names(results) {
        let deps = &results[project];
        println!("**{}**\n", project);

        if deps.is_empty() {
            println!("  All dependencies up to date\n");
            continue;
        }

        for dep in deps {
            println!(
                "- {} `{}` -> `{}` ({})",
                dep.name,
                dep.current,
                dep.latest,
                dep.kind.label()
            );
        }
        println!();
    }
}

#[derive(Serialize)]
struct JsonOutput {
    projects: Vec<ProjectOutput>,
}

#[derive(Serialize)]
struct ProjectOutput {
    project: String,
    outdated: Vec<Upgrade>,
}

fn print_json(results: &HashMap<String, Vec<Upgrade>>) {
    let mut projects: Vec<(&String, &Vec<Upgrade>)> = results.iter().collect();
    projects.sort_by_key(|k| k.0);

    let output = JsonOutput {
        projects: projects
            .into_iter()
            .map(|(name, deps)| ProjectOutput {
                project: name.clone(),
                outdated: deps.clone(),
            })
            .collect(),
    };

    println!(
        "{}",
        serde_json::to_string_pretty(&output)
            .expect("json serialization of Upgrade/Vec<String> should not fail")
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
    rest.rsplit("/node_modules/").next()
}

fn pnpm_package_name_and_version(key: &str) -> Option<(String, String)> {
    let key = key.strip_prefix('/')?;

    let at = if key.starts_with('@') {
        let slash = key.find('/')?;
        key[slash + 1..].find('@')? + slash + 1
    } else {
        key.find('@')?
    };

    let name = key[..at].to_string();
    let version = key[at + 1..]
        .split('_')
        .next()
        .expect("version after @")
        .to_string();
    Some((name, version))
}

fn discover(root: &Path, max_depth: usize) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0)];
    let targets = ["package-lock.json", "pnpm-lock.yaml"];

    while let Some((dir, depth)) = stack.pop() {
        if depth > max_depth {
            continue;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("warning: cannot read {}: {}", dir.display(), e);
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("warning: cannot access entry: {}", e);
                    continue;
                }
            };
            let path = entry.path();

            if path.is_symlink() {
                continue;
            }

            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "node_modules" || name == "target" || name.starts_with('.') {
                    continue;
                }
                stack.push((path, depth + 1));
            } else if let Some(fname) = path.file_name().and_then(|n| n.to_str())
                && targets.contains(&fname)
            {
                results.push(path);
            }
        }
    }
    results
}

#[derive(Deserialize)]
struct PackageLock {
    packages: Option<HashMap<String, serde_json::Value>>,
}

#[derive(Deserialize)]
struct PnpmLockfile {
    packages: Option<HashMap<String, PnpmPackage>>,
}

type PnpmPackage = IgnoredAny;

fn status_phrase(code: u16) -> &'static str {
    match code {
        404 => "not found",
        429 => "rate limited",
        503 | 504 => "registry unavailable",
        _ => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_key_plain() {
        assert_eq!(package_name("node_modules/lodash"), Some("lodash"));
    }

    #[test]
    fn npm_key_scoped() {
        assert_eq!(
            package_name("node_modules/@babel/core"),
            Some("@babel/core")
        );
    }

    #[test]
    fn npm_key_nested() {
        assert_eq!(
            package_name("node_modules/foo/node_modules/bar"),
            Some("bar")
        );
    }

    #[test]
    fn npm_key_root() {
        assert_eq!(package_name(""), None);
    }

    #[test]
    fn npm_key_non_module() {
        assert_eq!(package_name("something-else"), None);
    }

    #[test]
    fn pnpm_key_plain() {
        assert_eq!(
            pnpm_package_name_and_version("/lodash@4.17.20"),
            Some(("lodash".into(), "4.17.20".into()))
        );
    }

    #[test]
    fn pnpm_key_scoped() {
        assert_eq!(
            pnpm_package_name_and_version("/@babel/core@7.24.0"),
            Some(("@babel/core".into(), "7.24.0".into()))
        );
    }

    #[test]
    fn pnpm_key_peer_suffix() {
        assert_eq!(
            pnpm_package_name_and_version("/lodash@4.17.20_react@18.0.0"),
            Some(("lodash".into(), "4.17.20".into()))
        );
    }

    #[test]
    fn pnpm_key_invalid() {
        assert_eq!(pnpm_package_name_and_version("no-leading-slash"), None);
    }

    #[test]
    fn pnpm_key_no_version() {
        assert_eq!(pnpm_package_name_and_version("/package"), None);
    }

    #[test]
    fn parse_npm_lockfile() {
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
        let mut projects = HashSet::new();

        parse_npm(
            Path::new("package-lock.json"),
            contents,
            &mut entries,
            &mut projects,
        )
        .unwrap();

        assert_eq!(projects.len(), 1);
        assert!(projects.contains("test-pkg"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].package, "lodash");
        assert_eq!(entries[0].version, semver::Version::new(4, 17, 20));
    }

    #[test]
    fn parse_npm_malformed() {
        let result = parse_npm(
            Path::new("x.json"),
            "not json",
            &mut Vec::new(),
            &mut HashSet::new(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn parse_npm_no_packages() {
        let contents = r#"{"name":"x","version":"1.0","lockfileVersion":3,"packages":{}}"#;
        let mut entries = Vec::new();
        let mut projects = HashSet::new();

        parse_npm(Path::new("x.json"), contents, &mut entries, &mut projects).unwrap();

        assert!(entries.is_empty());
    }

    #[test]
    fn parse_npm_no_packages_field() {
        let contents = r#"{"name":"x","version":"1.0","lockfileVersion":1,"requires":true}"#;
        let result = parse_npm(
            Path::new("x.json"),
            contents,
            &mut Vec::new(),
            &mut HashSet::new(),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("lockfile v1"));
    }

    #[test]
    fn parse_pnpm_lockfile() {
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
        let mut projects = HashSet::new();

        parse_pnpm(
            Path::new("test/pnpm/pnpm-lock.yaml"),
            contents,
            &mut entries,
            &mut projects,
        )
        .unwrap();

        assert_eq!(projects.len(), 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].package, "lodash");
        assert_eq!(entries[0].version, semver::Version::new(4, 17, 20));
    }

    #[test]
    fn parse_pnpm_malformed() {
        let result = parse_pnpm(
            Path::new("x.yaml"),
            "[[[invalid yaml",
            &mut Vec::new(),
            &mut HashSet::new(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn parse_pnpm_no_packages_section() {
        let contents = "lockfileVersion: '6.0'\nimporters:\n  .: {}\n";
        let mut entries = Vec::new();
        let mut projects = HashSet::new();

        parse_pnpm(Path::new("x.yaml"), contents, &mut entries, &mut projects).unwrap();

        assert!(entries.is_empty());
    }

    #[test]
    fn discover_finds_both() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let found = discover(&dir, 3);
        let fnames: Vec<String> = found
            .iter()
            .filter_map(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
            })
            .collect();
        assert!(fnames.contains(&"package-lock.json".to_string()));
        assert!(fnames.contains(&"pnpm-lock.yaml".to_string()));
    }

    #[test]
    fn discover_empty_dir() {
        let dir = PathBuf::from("/nonexistent");
        let found = discover(&dir, 5);
        assert!(found.is_empty());
    }

    #[test]
    fn results_groups_by_project() {
        let entries = vec![
            LockedDep {
                project: "proj-a".into(),
                package: "lodash".into(),
                version: semver::Version::new(4, 17, 20),
            },
            LockedDep {
                project: "proj-a".into(),
                package: "express".into(),
                version: semver::Version::new(4, 19, 0),
            },
            LockedDep {
                project: "proj-b".into(),
                package: "lodash".into(),
                version: semver::Version::new(4, 17, 21),
            },
        ];

        let mut latest: HashMap<String, semver::Version> = HashMap::new();
        latest.insert("lodash".into(), semver::Version::new(4, 17, 21));
        latest.insert("express".into(), semver::Version::new(5, 0, 0));

        let mut projects: HashSet<String> = HashSet::new();
        projects.insert("proj-a".into());
        projects.insert("proj-b".into());

        let results = collect_results(&entries, &latest, &projects);

        assert_eq!(results.len(), 2);
        assert_eq!(results.get("proj-a").unwrap().len(), 2);
        assert_eq!(results.get("proj-b").unwrap().len(), 0);
    }

    #[test]
    fn results_none_outdated() {
        let entries = vec![LockedDep {
            project: "p".into(),
            package: "lodash".into(),
            version: semver::Version::new(4, 17, 21),
        }];

        let mut latest: HashMap<String, semver::Version> = HashMap::new();
        latest.insert("lodash".into(), semver::Version::new(4, 17, 21));

        let mut projects: HashSet<String> = HashSet::new();
        projects.insert("p".into());

        let results = collect_results(&entries, &latest, &projects);
        assert!(results["p"].is_empty());
    }

    #[test]
    fn upgrade_kind_major() {
        let installed = semver::Version::new(1, 0, 0);
        let latest = semver::Version::new(2, 0, 0);
        assert!(matches!(Kind::classify(&installed, &latest), Kind::Major));
    }

    #[test]
    fn upgrade_kind_minor() {
        let installed = semver::Version::new(1, 0, 0);
        let latest = semver::Version::new(1, 1, 0);
        assert!(matches!(Kind::classify(&installed, &latest), Kind::Minor));
    }

    #[test]
    fn upgrade_kind_patch() {
        let installed = semver::Version::new(1, 0, 0);
        let latest = semver::Version::new(1, 0, 1);
        assert!(matches!(Kind::classify(&installed, &latest), Kind::Patch));
    }

    #[test]
    fn exit_zero_when_all_up_to_date() {
        let results: HashMap<String, Vec<Upgrade>> = HashMap::from([("p".into(), vec![])]);
        assert!(!results.values().any(|d| !d.is_empty()));
    }

    #[test]
    fn exit_nonzero_when_upgrades_exist() {
        let mut results: HashMap<String, Vec<Upgrade>> = HashMap::new();
        results.insert("p".into(), vec![]);
        assert!(!results.values().any(|d| !d.is_empty()));

        results.insert(
            "p".into(),
            vec![Upgrade {
                name: "foo".into(),
                current: "1.0.0".into(),
                latest: "2.0.0".into(),
                kind: Kind::Major,
            }],
        );
        assert!(results.values().any(|d| !d.is_empty()));
    }

    #[test]
    fn project_name_falls_back_to_dir() {
        let name = project_name_for(Path::new("tests/pnpm/pnpm-lock.yaml"));
        assert_eq!(name, "pnpm");
    }

    #[test]
    fn project_name_from_package_json() {
        let name = project_name_for(Path::new("tests/npm/package-lock.json"));
        assert_eq!(name, "test_package");
    }

    #[test]
    fn kind_label() {
        assert_eq!(Kind::Major.label(), "major");
        assert_eq!(Kind::Minor.label(), "minor");
        assert_eq!(Kind::Patch.label(), "patch");
    }

    #[test]
    fn kind_ansi_code() {
        assert_eq!(Kind::Major.ansi_code(), "\x1b[31m");
        assert_eq!(Kind::Minor.ansi_code(), "\x1b[34m");
        assert_eq!(Kind::Patch.ansi_code(), "\x1b[32m");
    }
}
