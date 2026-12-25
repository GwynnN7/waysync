use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use console::style;
use dialoguer::Confirm;
use walkdir::WalkDir;

use crate::manifest::Manifest;
use crate::state::State;

static LOCAL_BUILD_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Parsed package specification.
pub enum PackageSpec {
    /// Standard package (native or AUR), installed via `paru -S`.
    Standard(String),
    /// Explicit AUR package (`aur:<name>`), installed via `paru -S --aur`.
    Aur(String),
    /// Local PKGBUILD package (`local:<name>`), located in `packages/{name}/`.
    Local(String),
}

/// Metadata extracted from a local package's `.SRCINFO` / `PKGBUILD`.
struct LocalPkgInfo {
    names: Vec<String>,
    version: Option<String>,
}

/// A throwaway copy of a local package recipe.
///
/// `makepkg` and `paru -Ui` write source checkouts, archives, `.SRCINFO`, and may
/// refresh the `pkgver` assignment in a PKGBUILD. Building from this copy keeps
/// the managed dotfiles repository clean and safe to pull.
struct LocalPackageBuildDir {
    path: PathBuf,
}

impl LocalPackageBuildDir {
    fn create(repo_path: &Path, name: &str) -> Result<Self> {
        let source = repo_path.join("packages").join(name);
        if !source.is_dir() {
            bail!("Local package directory not found: {}", source.display());
        }

        let path = create_temp_build_dir()?;
        if let Err(error) = copy_package_recipe(&source, &path) {
            let _ = fs::remove_dir_all(&path);
            return Err(error);
        }

        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for LocalPackageBuildDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path) {
            eprintln!(
                "Warning: could not remove temporary package build directory {}: {}",
                self.path.display(),
                error
            );
        }
    }
}

fn build_temp_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("WAYSYNC_BUILD_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(cache).join("waysync").join("builds");
    }
    if let Some(cache) = dirs::cache_dir() {
        return cache.join("waysync").join("builds");
    }
    std::env::temp_dir()
}

fn create_temp_build_dir() -> Result<PathBuf> {
    let root = build_temp_root();
    fs::create_dir_all(&root).with_context(|| {
        format!(
            "Could not create package build root directory {}",
            root.display()
        )
    })?;

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    for _ in 0..32 {
        let sequence = LOCAL_BUILD_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!(
            "waysync-package-build-{}-{}-{}",
            std::process::id(),
            timestamp,
            sequence
        ));

        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Could not create temporary package build directory {}",
                        path.display()
                    )
                });
            }
        }
    }

    bail!("Could not allocate a unique temporary package build directory")
}

fn copy_package_recipe(source: &Path, destination: &Path) -> Result<()> {
    for entry in WalkDir::new(source)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            let relative = entry
                .path()
                .strip_prefix(source)
                .expect("WalkDir entry should be inside its root");
            !(relative.components().count() == 1
                && entry.file_type().is_dir()
                && is_generated_build_entry(entry.path(), entry.file_type()))
        })
    {
        let entry = entry.with_context(|| {
            format!(
                "Could not read local package recipe at {}",
                source.display()
            )
        })?;
        let source_path = entry.path();
        let relative = source_path
            .strip_prefix(source)
            .expect("WalkDir entry should be inside its root");

        if relative.as_os_str().is_empty() {
            continue;
        }

        // An earlier Waysync version may have left build output behind. Do not
        // copy that output into this isolated build either.
        if relative.components().count() == 1
            && is_generated_build_entry(source_path, entry.file_type())
        {
            continue;
        }

        let destination_path = destination.join(relative);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&destination_path).with_context(|| {
                format!(
                    "Could not create package build directory {}",
                    destination_path.display()
                )
            })?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = destination_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(source_path, &destination_path).with_context(|| {
                format!(
                    "Could not copy package recipe file {} to {}",
                    source_path.display(),
                    destination_path.display()
                )
            })?;
            fs::set_permissions(&destination_path, fs::metadata(source_path)?.permissions())?;
        } else if entry.file_type().is_symlink() {
            copy_symlink(source_path, &destination_path)?;
        }
    }

    Ok(())
}

#[cfg(unix)]
fn copy_symlink(source: &Path, destination: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;

    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    symlink(fs::read_link(source)?, destination).with_context(|| {
        format!(
            "Could not copy package recipe symlink {} to {}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(())
}

#[cfg(not(unix))]
fn copy_symlink(source: &Path, _destination: &Path) -> Result<()> {
    bail!(
        "Local package recipe contains unsupported symlink: {}",
        source.display()
    )
}

fn is_generated_build_entry(path: &Path, file_type: fs::FileType) -> bool {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return false;
    };

    matches!(name, ".SRCINFO" | "src" | "pkg" | "pkgdir")
        || name.contains(".pkg.tar.")
        || name.contains(".src.tar.")
        // Source checkouts produced by VCS PKGBUILDs are usually named after
        // the package rather than `src`. Treat only untracked Git checkouts as
        // generated output, so normal recipe directories are never removed.
        || (file_type.is_dir() && path.join(".git").exists())
}

pub fn parse_package_spec(spec: &str) -> PackageSpec {
    if let Some(name) = spec.strip_prefix("local:") {
        PackageSpec::Local(name.to_string())
    } else if let Some(name) = spec.strip_prefix("aur:") {
        PackageSpec::Aur(name.to_string())
    } else {
        PackageSpec::Standard(spec.to_string())
    }
}

/// Check if a PKGBUILD defines a dynamic `pkgver()` function.
fn pkgbuild_has_pkgver_func(package_dir: &Path) -> bool {
    let pkgbuild_path = package_dir.join("PKGBUILD");
    if let Ok(content) = std::fs::read_to_string(pkgbuild_path) {
        content.lines().any(|line| {
            let trimmed = line.trim();
            trimmed.starts_with("pkgver()") || trimmed.starts_with("function pkgver")
        })
    } else {
        false
    }
}

/// Extract package names and full target version (`[epoch:]pkgver-pkgrel`) from `packages/{dir_name}`.
fn resolve_local_pkg_info_in_dir(package_dir: &Path, fallback_name: &str) -> LocalPkgInfo {
    if let Ok(output) = Command::new("makepkg")
        .arg("--printsrcinfo")
        .current_dir(package_dir)
        .output()
    {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let mut names = Vec::new();
            let mut pkgver = None;
            let mut pkgrel = None;
            let mut epoch = None;

            for line in stdout.lines() {
                let trimmed = line.trim();
                if let Some(name) = trimmed.strip_prefix("pkgname = ") {
                    names.push(name.to_owned());
                } else if let Some(ver) = trimmed.strip_prefix("pkgver = ") {
                    pkgver = Some(ver.to_owned());
                } else if let Some(rel) = trimmed.strip_prefix("pkgrel = ") {
                    pkgrel = Some(rel.to_owned());
                } else if let Some(ep) = trimmed.strip_prefix("epoch = ") {
                    if !ep.is_empty() && ep != "0" {
                        epoch = Some(ep.to_owned());
                    }
                }
            }

            let version = match (epoch, pkgver, pkgrel) {
                (Some(ep), Some(ver), Some(rel)) => Some(format!("{}:{}-{}", ep, ver, rel)),
                (None, Some(ver), Some(rel)) => Some(format!("{}-{}", ver, rel)),
                _ => None,
            };

            if !names.is_empty() {
                return LocalPkgInfo { names, version };
            }
        }
    }

    let pkgbuild_path = package_dir.join("PKGBUILD");
    if let Ok(content) = std::fs::read_to_string(&pkgbuild_path) {
        for line in content.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("pkgname=") {
                let cleaned = rest.trim_matches(|c| c == '(' || c == ')' || c == '"' || c == '\'');
                let names: Vec<String> = cleaned
                    .split_whitespace()
                    .map(|s| s.trim_matches(|c| c == '"' || c == '\'').to_string())
                    .filter(|s| !s.is_empty() && !s.contains('\x24'))
                    .collect();
                if !names.is_empty() {
                    return LocalPkgInfo {
                        names,
                        version: None,
                    };
                }
            }
        }
    }

    LocalPkgInfo {
        names: vec![fallback_name.to_string()],
        version: None,
    }
}

/// Get the currently installed version of a package via `pacman -Q <name>`.
fn get_installed_version(name: &str) -> Option<String> {
    let output = Command::new("pacman")
        .args(["-Q", name])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.split_whitespace().nth(1).map(str::to_owned)
}

/// Compare two Arch package versions using `vercmp`.
/// Returns `true` if `installed` is older than `target` (`vercmp` < 0).
fn is_version_older(installed: &str, target: &str) -> bool {
    if let Ok(output) = Command::new("vercmp").args([installed, target]).output() {
        if output.status.success() {
            let cmp = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<i32>()
                .unwrap_or(0);
            return cmp < 0;
        }
    }
    installed != target
}

/// Check whether a local package in `packages/{name}` needs to be built/updated.
fn local_package_needs_build(pkg_dir: &Path, name: &str) -> Result<bool> {
    if !pkg_dir.exists() {
        bail!("Local package directory not found: {}", pkg_dir.display());
    }

    let initial_info = resolve_local_pkg_info_in_dir(pkg_dir, name);

    // If any split/target package is not installed yet, we must build it.
    if initial_info
        .names
        .iter()
        .any(|p| !is_exact_package_installed(p))
    {
        return Ok(true);
    }

    // If the PKGBUILD has a dynamic `pkgver()` function (e.g. git package),
    // run `makepkg -od --noconfirm` to fetch latest sources and refresh `pkgver`
    // without compiling.
    if pkgbuild_has_pkgver_func(pkg_dir) {
        println!(
            "  Checking upstream sources for local package: {}...",
            style(name).cyan()
        );
        let status = Command::new("makepkg")
            .args(["-od", "--noconfirm"])
            .current_dir(pkg_dir)
            .status()
            .with_context(|| format!("Could not refresh sources for local:{name}"))?;
        if !status.success() {
            bail!("Source refresh failed for local:{name}");
        }
    }

    let updated_info = resolve_local_pkg_info_in_dir(pkg_dir, name);
    let Some(target_ver) = updated_info.version else {
        return Ok(true);
    };

    for pkg in &updated_info.names {
        match get_installed_version(pkg) {
            Some(installed_ver) => {
                if is_version_older(&installed_ver, &target_ver) {
                    println!(
                        "  Update available for {} ({} → {})",
                        style(pkg).cyan(),
                        style(installed_ver).dim(),
                        style(&target_ver).green()
                    );
                    return Ok(true);
                }
            }
            None => return Ok(true),
        }
    }

    println!(
        "  {} is already up to date ({}), skipping",
        name,
        style(&target_ver).dim()
    );
    Ok(false)
}

/// Ask user how to proceed if an interactive package installation still fails.
fn prompt_package_failure(label: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("Package step failed for '{label}'; continuing with other components");
    }
    let choices = &[
        "Skip failed step and continue other components",
        "Retry interactive installation",
    ];
    let selection = crate::menu::select(
        &format!("Package step failed for '{}'. How to proceed?", label),
        choices,
        0,
    )?;

    match selection {
        1 => Ok(true), // Retry
        _ => bail!("Package step skipped after failure: {}", label),
    }
}

/// Unified runner for all package operations (Standard, AUR, and Local):
/// 1. Attempts automatic execution with `--noconfirm` (`auto_args`).
/// 2. If that fails (e.g. conflict or provider prompt), automatically drops into
///    interactive mode (`interactive_args`, without `--noconfirm`).
/// 3. If interactive mode also fails, default to skipping the failed step.
///
/// Errors are returned so the engine can continue without recording false success.
fn run_with_interactive_fallback(
    label: &str,
    program: &str,
    auto_args: &[String],
    interactive_args: &[String],
    current_dir: Option<&Path>,
) -> Result<()> {
    let mut command = Command::new(program);
    command.args(auto_args);
    if let Some(dir) = current_dir {
        command.current_dir(dir);
    }
    let status = command
        .status()
        .with_context(|| format!("Failed to run {} for {}", program, label))?;

    if status.success() {
        return Ok(());
    }

    if !std::io::stdin().is_terminal() {
        bail!("Package step failed for '{label}' (no interactive terminal)");
    }
    println!(
        "  {} Automatic install failed for '{}'. Retrying interactively...",
        style("!").yellow().bold(),
        style(label).yellow()
    );

    loop {
        let mut retry_command = Command::new(program);
        retry_command.args(interactive_args);
        if let Some(dir) = current_dir {
            retry_command.current_dir(dir);
        }
        let retry = retry_command
            .status()
            .with_context(|| format!("Failed to run interactive {} for {}", program, label))?;

        if retry.success() {
            return Ok(());
        }

        if !prompt_package_failure(label)? {
            bail!("Package step skipped after failure: {label}");
        }
    }
}

/// Ensure paru (AUR helper) is installed.
pub fn ensure_paru() -> Result<()> {
    if Command::new("paru")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return Ok(());
    }

    println!("paru not found, installing paru-bin...");
    let temporary = tempfile::tempdir()?;
    let build_path = temporary.path().join("paru-bin");
    let tmp = build_path.as_path();
    let status = Command::new("git")
        .args(["clone", "https://aur.archlinux.org/paru-bin.git"])
        .arg(tmp)
        .status()
        .context("Failed to clone paru-bin")?;
    if !status.success() {
        bail!("Failed to clone paru-bin from AUR");
    }

    let auto_args = vec!["-si".to_string(), "--noconfirm".to_string()];
    let interactive_args = vec!["-si".to_string()];
    let res = run_with_interactive_fallback(
        "paru-bin",
        "makepkg",
        &auto_args,
        &interactive_args,
        Some(tmp),
    );
    res?;

    println!("paru installed successfully.");
    Ok(())
}

/// Check if an exact package name is installed via pacman (`pacman -Qq`).
fn is_exact_package_installed(name: &str) -> bool {
    Command::new("pacman")
        .args(["-Qq", name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Install packages. `repo_path` is the dotfiles repo root (for local PKGBUILDs).
pub fn install_packages(packages: &[String], repo_path: &Path, needed: bool) -> Result<()> {
    let mut standard = Vec::new();
    let mut aur = Vec::new();
    let mut local = Vec::new();

    for spec in packages {
        match parse_package_spec(spec) {
            PackageSpec::Standard(name) => standard.push(name),
            PackageSpec::Aur(name) => aur.push(name),
            PackageSpec::Local(name) => local.push(name),
        }
    }

    // 1. Explicit AUR packages (`aur:<name>`)
    for pkg in aur {
        let label = format!("aur:{}", pkg);
        println!("  Installing/checking AUR package: {}", pkg);

        let mut base_args = vec!["-S".to_string(), "--aur".to_string()];
        if needed {
            base_args.push("--needed".to_string());
        } else {
            base_args.push("--rebuild".to_string());
        }

        let mut auto_args = base_args.clone();
        auto_args.push("--noconfirm".to_string());
        auto_args.push(pkg.clone());

        let mut interactive_args = base_args;
        interactive_args.push(pkg);

        run_with_interactive_fallback(&label, "paru", &auto_args, &interactive_args, None)?;
    }

    // 2. Standard packages (native or AUR via `paru -S`)
    if !standard.is_empty() {
        let label = standard.join(", ");
        println!("  Installing/checking packages: {}", label);

        let mut base_args = vec!["-S".to_string()];
        if needed {
            base_args.push("--needed".to_string());
        } else {
            base_args.push("--rebuild".to_string());
        }

        let mut auto_args = base_args.clone();
        auto_args.push("--noconfirm".to_string());
        auto_args.extend(standard.clone());

        let mut interactive_args = base_args;
        interactive_args.extend(standard);

        run_with_interactive_fallback(&label, "paru", &auto_args, &interactive_args, None)?;
    }

    // 3. Local PKGBUILD packages (`local:<name>`) built via `paru -Ui`
    for name in local {
        let build_dir = LocalPackageBuildDir::create(repo_path, &name)?;

        if needed && !local_package_needs_build(build_dir.path(), &name)? {
            continue;
        }

        let label = format!("local:{}", name);
        println!("  Building local package: {}", name);

        let mut base_args = vec!["-Ui".to_string()];
        if !needed {
            base_args.push("--rebuild".to_string());
        }

        let mut auto_args = base_args.clone();
        auto_args.push("--noconfirm".to_string());

        let interactive_args = base_args;

        run_with_interactive_fallback(
            &label,
            "paru",
            &auto_args,
            &interactive_args,
            Some(build_dir.path()),
        )?;
    }

    Ok(())
}

/// Resolve manifest package specs to the concrete package names managed by pacman.
///
/// This makes `foo`, `aur:foo`, and a local PKGBUILD that produces `foo` compare as
/// the same package when deciding whether it is still needed by another component.
pub fn package_names_for_specs(packages: &[String], repo_path: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for spec in packages {
        names.extend(names_for_package_audit(spec, repo_path)?);
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// Let libalpm plan the whole removal transaction, including versioned and virtual
/// dependencies. Keep targets required by packages outside this transaction.
fn removable_packages(names: &[String]) -> Result<Vec<String>> {
    let output = Command::new("pacman")
        .args(["-R", "--unneeded", "--print", "--print-format", "%n", "--"])
        .args(names)
        .env("LC_ALL", "C")
        .output()
        .context("Failed to plan dependency-safe package removal")?;
    if !output.status.success() {
        bail!(
            "Could not plan package removal: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut removable = Vec::new();
    for line in String::from_utf8(output.stdout)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != "there is nothing to do")
    {
        if !names.iter().any(|name| name == line) {
            bail!("Unexpected package in removal plan: {line}");
        }
        removable.push(line.to_string());
    }
    removable.sort();
    removable.dedup();
    Ok(removable)
}

fn bare_package_name(spec: &str) -> &str {
    spec.split(['<', '>', '=']).next().unwrap_or(spec)
}

fn git_counterpart(name: &str) -> String {
    name.strip_suffix("-git")
        .map(str::to_string)
        .unwrap_or_else(|| format!("{name}-git"))
}

fn resolve_installed_removal_targets(
    package_names: &[String],
    installed: &std::collections::HashSet<String>,
) -> Vec<String> {
    let mut names: Vec<_> = package_names
        .iter()
        .filter_map(|raw| {
            let bare = bare_package_name(raw);
            if installed.contains(bare) {
                return Some(bare.to_string());
            }
            if !raw.contains(['<', '>', '=']) {
                let alternate = git_counterpart(bare);
                if installed.contains(&alternate) {
                    return Some(alternate);
                }
            }
            None
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Return the subset of `package_names` (including stable/`-git` counterparts)
/// that are currently installed according to pacman.
pub fn installed_removal_candidates(package_names: &[String]) -> Result<Vec<String>> {
    if package_names.is_empty() {
        return Ok(Vec::new());
    }
    let installed = installed_package_names()?;
    Ok(resolve_installed_removal_targets(package_names, &installed))
}

/// Remove only candidates that no installed package still needs. Never cascade,
/// disable dependency checks, or recursively remove dependencies/orphans.
pub fn uninstall_package_names(package_names: &[String]) -> Result<()> {
    if package_names.is_empty() {
        return Ok(());
    }
    let installed = installed_package_names()?;
    let names = resolve_installed_removal_targets(package_names, &installed);
    if names.is_empty() {
        return Ok(());
    }
    let removable = removable_packages(&names)?;
    for name in names.iter().filter(|name| !removable.contains(name)) {
        println!("  Keeping {name}: required by another installed package.");
    }
    if removable.is_empty() {
        return Ok(());
    }
    println!("  Uninstalling unneeded packages: {}", removable.join(", "));
    let mut automatic = vec![
        "pacman".to_string(),
        "-R".to_string(),
        "--unneeded".to_string(),
        "--noconfirm".to_string(),
        "--".to_string(),
    ];
    automatic.extend(removable.clone());
    let mut interactive = vec![
        "pacman".to_string(),
        "-R".to_string(),
        "--unneeded".to_string(),
        "--".to_string(),
    ];
    interactive.extend(removable);
    run_with_interactive_fallback(
        "dependency-safe package removal",
        "sudo",
        &automatic,
        &interactive,
        None,
    )
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::package_names_for_specs;

    fn temporary_test_root(label: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "waysync-{}-{}-{}",
            label,
            std::process::id(),
            unique
        ))
    }

    #[test]
    fn local_specs_resolve_to_the_package_names_they_produce() {
        let root = temporary_test_root("package-spec-test");
        let package_dir = root.join("packages/theme");
        std::fs::create_dir_all(&package_dir).unwrap();
        std::fs::write(
            package_dir.join("PKGBUILD"),
            "pkgname=('shared-theme' 'theme-extra')\npkgver=1\npkgrel=1\narch=('any')\npackage_shared-theme() { :; }\npackage_theme-extra() { :; }\n",
        )
        .unwrap();

        let names =
            package_names_for_specs(&["aur:shared-theme".into(), "local:theme".into()], &root)
                .unwrap();

        assert_eq!(names, vec!["shared-theme", "theme-extra"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn uninstall_resolves_stable_and_git_counterparts() {
        use std::collections::HashSet;
        let installed: HashSet<String> = ["astra-atlas", "papirus-folders-git", "pinned"]
            .into_iter()
            .map(String::from)
            .collect();
        let targets = super::resolve_installed_removal_targets(
            &[
                "astra-atlas-git".into(),
                "papirus-folders".into(),
                "pinned>=1.0".into(),
                "pinned-git>=1.0".into(),
                "not-installed".into(),
            ],
            &installed,
        );
        assert_eq!(targets, vec!["astra-atlas", "papirus-folders-git", "pinned"]);
    }

    #[test]
    fn bare_package_name_strips_version_constraints() {
        assert_eq!(super::bare_package_name("foo>=1.2"), "foo");
        assert_eq!(super::bare_package_name("bar=2.0-1"), "bar");
        assert_eq!(super::bare_package_name("baz<3"), "baz");
        assert_eq!(super::bare_package_name("plain-pkg"), "plain-pkg");
    }
}

#[cfg(test)]
mod recipe_input_tests {
    use super::*;

    #[test]
    fn isolated_builds_preserve_bundled_source_archives() {
        let (_root, config) = crate::test_support::fixture();
        let recipe = config.repo_dir.join("packages/example");
        crate::test_support::write(recipe.join("PKGBUILD"), "pkgname=example\n");
        crate::test_support::write(recipe.join("bundled-source.zip"), "recipe input");
        crate::test_support::write(recipe.join("src/generated"), "build output");
        let build = LocalPackageBuildDir::create(&config.repo_dir, "example").unwrap();
        assert_eq!(
            fs::read_to_string(build.path().join("bundled-source.zip")).unwrap(),
            "recipe input"
        );
        assert!(!build.path().join("src").exists());
        assert!(recipe.join("src/generated").exists());
    }
}

/// Query the actual package database once per reconciliation, without escalating.
/// Errors are not treated as missing packages: a broken query must not trigger installs.
pub fn installed_package_names() -> Result<std::collections::HashSet<String>> {
    let output = Command::new("pacman")
        .arg("-Qq")
        .output()
        .context("Failed to query installed packages with pacman -Qq")?;
    if !output.status.success() {
        bail!(
            "Could not query installed packages: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)
        .context("Invalid package database output")?
        .lines()
        .map(str::to_string)
        .collect())
}

/// Resolve split local packages from isolated metadata; never assume the recipe
/// directory is the installed package name when deciding whether a repair is needed.
pub fn names_for_package_audit(spec: &str, repo_path: &Path) -> Result<Vec<String>> {
    match parse_package_spec(spec) {
        PackageSpec::Standard(name) => {
            Ok(vec![name.rsplit('/').next().unwrap_or(&name).to_string()])
        }
        PackageSpec::Aur(name) => Ok(vec![name]),
        PackageSpec::Local(name) => {
            let build = LocalPackageBuildDir::create(repo_path, &name)?;
            let output = Command::new("makepkg")
                .arg("--printsrcinfo")
                .current_dir(build.path())
                .output()
                .with_context(|| format!("Failed to read package names for local:{name}"))?;
            if !output.status.success() {
                bail!(
                    "Could not read package names for local:{name}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            let names: Vec<_> = String::from_utf8(output.stdout)?
                .lines()
                .filter_map(|line| line.trim().strip_prefix("pkgname = ").map(str::to_string))
                .filter(|name| {
                    !name.is_empty()
                        && !name.starts_with('-')
                        && !name.contains(char::is_whitespace)
                })
                .collect();
            if names.is_empty() {
                bail!("No package names in metadata for local:{name}");
            }
            Ok(names)
        }
    }
}

/// Accept installed stable/Git counterparts as requested by this personal setup,
/// then let libalpm handle declared Provides and versioned requirements.
pub fn requirement_satisfied(
    name: &str,
    installed: &std::collections::HashSet<String>,
) -> Result<bool> {
    if installed.contains(name) {
        return Ok(true);
    }
    let versioned = name.contains(['<', '>', '=']);
    if !versioned {
        let alternate = name
            .strip_suffix("-git")
            .map(str::to_string)
            .unwrap_or_else(|| format!("{name}-git"));
        if installed.contains(&alternate) {
            return Ok(true);
        }
    }
    let output = Command::new("pacman")
        .args(["-T", name])
        .output()
        .context("Failed to check installed package providers")?;
    match output.status.code() {
        Some(0) if output.stdout.is_empty() => Ok(true),
        Some(127) => Ok(false),
        _ => bail!(
            "Could not check providers for {name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

pub fn missing_specs(specs: &[String], repo: &Path) -> Result<Vec<String>> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let installed = installed_package_names()?;
    let mut missing = Vec::new();
    for spec in specs {
        let mut satisfied = true;
        for name in names_for_package_audit(spec, repo)? {
            if !requirement_satisfied(&name, &installed)? {
                satisfied = false;
            }
        }
        if !satisfied {
            missing.push(spec.clone());
        }
    }
    Ok(missing)
}

/// Upgrade official packages first, then AUR/devel packages, then Flatpaks (if installed).
/// An AUR or Flatpak failure must not prevent local recipes/configuration from being
/// processed after a successful repository upgrade.
pub fn upgrade_system(ignored: &[String]) -> Result<Vec<String>> {
    ensure_paru()?;
    let run = |base: &[&str]| -> Result<bool> {
        let mut command = Command::new("paru");
        command.args(base);
        if !ignored.is_empty() {
            command.args(["--ignore", &ignored.join(",")]);
        }
        Ok(command
            .status()
            .context("Failed to run system upgrade")?
            .success())
    };
    println!("Updating system packages…");
    if !run(&["-Syu", "--repo"])? {
        bail!("Repository upgrade failed; package sync stopped");
    }
    let mut errors = Vec::new();
    println!("Updating AUR packages…");
    match run(&["-Su", "--aur", "--devel"]) {
        Ok(true) => {}
        Ok(false) => errors.push("AUR upgrade failed".into()),
        Err(error) => errors.push(format!("AUR upgrade: {error:#}")),
    }
    if let Err(error) = upgrade_flatpaks() {
        errors.push(format!("Flatpak upgrade: {error:#}"));
    }
    Ok(errors)
}

fn upgrade_flatpaks() -> Result<()> {
    let available = Command::new("flatpak")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !available {
        return Ok(());
    }
    println!("Updating Flatpak packages…");
    let mut command = Command::new("flatpak");
    command.arg("update");
    if !std::io::stdin().is_terminal() {
        command.args(["-y", "--noninteractive"]);
    }
    let status = command.status().context("Failed to run flatpak update")?;
    if !status.success() {
        bail!("flatpak update exited with {status}");
    }
    Ok(())
}

/// Check one enabled local recipe without replacing an installed accepted variant.
pub fn update_local_package(spec: &str, repo: &Path) -> Result<()> {
    let names = names_for_package_audit(spec, repo)?;
    let installed = installed_package_names()?;
    if names.iter().any(|name| !installed.contains(name)) {
        let mut provided = true;
        for name in &names {
            if !requirement_satisfied(name, &installed)? {
                provided = false;
            }
        }
        if provided {
            return Ok(());
        }
    }
    install_packages(&[spec.to_string()], repo, true)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoveComponentStatus {
    pub name: String,
    pub category: Option<String>,
    pub enabled: bool,
    pub declared_packages: Vec<String>,
    pub installed_packages: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnmanagedPackage {
    pub name: String,
    pub version: String,
    pub size: String,
    pub install_sort_key: i64,
    pub install_date: String,
    pub description: String,
    pub foreign: bool,
    pub system_core: bool,
}

fn query_pacman_list(args: &[&str], empty_exit_ok: bool) -> Result<Vec<String>> {
    let output = Command::new("pacman")
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .with_context(|| format!("Failed to run pacman {}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if empty_exit_ok && output.stdout.is_empty() && stderr.trim().is_empty() {
            return Ok(Vec::new());
        }
        bail!(
            "pacman {} failed: {}",
            args.join(" "),
            stderr.trim()
        );
    }
    Ok(String::from_utf8(output.stdout)
        .context("Invalid pacman output")?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// Return currently orphaned packages (`pacman -Qdtq`).
pub fn orphan_package_names() -> Result<Vec<String>> {
    query_pacman_list(&["-Qdtq"], true)
}

fn is_system_core_package(name: &str) -> bool {
    matches!(
        name,
        "base"
            | "base-devel"
            | "linux"
            | "linux-lts"
            | "linux-zen"
            | "linux-hardened"
            | "linux-firmware"
            | "amd-ucode"
            | "intel-ucode"
            | "paru"
            | "paru-bin"
            | "yay"
            | "yay-bin"
            | "pacman"
            | "sudo"
            | "grub"
            | "refind"
            | "efibootmgr"
            | "efitools"
            | "sbctl"
            | "btrfs-progs"
            | "dosfstools"
            | "e2fsprogs"
            | "exfatprogs"
            | "f2fs-tools"
            | "jfsutils"
            | "ntfs-3g"
            | "xfsprogs"
            | "lvm2"
            | "cryptsetup"
            | "networkmanager"
            | "iwd"
            | "openssh"
            | "archlinux-keyring"
    ) || name.starts_with("linux-")
        || name.starts_with("cachyos-")
        || name.starts_with("limine")
        || name.starts_with("mkinitcpio")
        || name.starts_with("systemd")
        || name.ends_with("-firmware")
        || name.ends_with("-ucode")
}

fn month_number(abbrev: &str) -> Option<u32> {
    match abbrev {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

/// Parse `LC_ALL=C` pacman Install Date (e.g. `Thu Dec 10 21:28:12 2026`)
/// into a sortable integer `YYYYMMDDHHMMSS` and display date `YYYY-MM-DD`.
fn parse_install_date(raw: &str) -> (i64, String) {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() >= 5 {
        // ctime format: Wday Mon DD HH:MM:SS YYYY
        if let (Some(month), Ok(day), Ok(year)) = (
            month_number(parts[1]),
            parts[2].parse::<u32>(),
            parts[4].parse::<i64>(),
        ) {
            let hms: Vec<u32> = parts[3]
                .split(':')
                .filter_map(|t| t.parse::<u32>().ok())
                .collect();
            let (hour, min, sec) = if hms.len() == 3 {
                (hms[0], hms[1], hms[2])
            } else {
                (0, 0, 0)
            };
            let sort_key = year * 10_000_000_000
                + i64::from(month) * 100_000_000
                + i64::from(day) * 1_000_000
                + i64::from(hour) * 10_000
                + i64::from(min) * 100
                + i64::from(sec);
            return (sort_key, format!("{year:04}-{month:02}-{day:02}"));
        }
    }
    (0, String::new())
}

fn parse_pacman_qi_blocks(stdout: &str, foreign: &HashSet<String>) -> Vec<UnmanagedPackage> {
    let mut packages = Vec::new();
    let mut current: HashMap<String, String> = HashMap::new();

    let flush = |fields: &mut HashMap<String, String>, out: &mut Vec<UnmanagedPackage>| {
        if let Some(name) = fields.remove("Name") {
            let (install_sort_key, install_date) = fields
                .get("Install Date")
                .map(|raw| parse_install_date(raw))
                .unwrap_or((0, String::new()));
            let is_foreign = foreign.contains(&name);
            let is_core = is_system_core_package(&name);
            out.push(UnmanagedPackage {
                name,
                version: fields.remove("Version").unwrap_or_default(),
                size: fields.remove("Installed Size").unwrap_or_default(),
                install_sort_key,
                install_date,
                description: fields.remove("Description").unwrap_or_default(),
                foreign: is_foreign,
                system_core: is_core,
            });
        }
        fields.clear();
    };

    for line in stdout.lines() {
        if line.trim().is_empty() {
            flush(&mut current, &mut packages);
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            if !key.is_empty() && !line.starts_with(' ') {
                current.insert(key.to_string(), value.trim().to_string());
            }
        }
    }
    flush(&mut current, &mut packages);
    packages
}

fn claimed_installed_packages(
    manifest: &Manifest,
    state: &State,
    repo_path: &Path,
) -> HashSet<String> {
    let mut managed = HashSet::new();
    for component in manifest.components.iter().filter(|c| c.is_install()) {
        if !state.is_installed(&component.name) {
            continue;
        }
        for spec in &component.packages {
            if let Ok(resolved) = names_for_package_audit(spec, repo_path) {
                for raw in resolved {
                    let bare = bare_package_name(&raw);
                    managed.insert(bare.to_string());
                    if !raw.contains(['<', '>', '=']) {
                        managed.insert(git_counterpart(bare));
                    }
                }
            }
        }
    }
    managed
}

fn build_remove_component_statuses(
    manifest: &Manifest,
    state: &State,
    repo_path: &Path,
    installed: &HashSet<String>,
) -> Result<Vec<RemoveComponentStatus>> {
    let remove_components = manifest.remove_components_for_profile(state.profile());
    if remove_components.is_empty() {
        return Ok(Vec::new());
    }
    let claimed = claimed_installed_packages(manifest, state, repo_path);
    let mut statuses = Vec::with_capacity(remove_components.len());
    for component in remove_components {
        let declared_packages = package_names_for_specs(&component.packages, repo_path)?;
        let installed_packages = resolve_installed_removal_targets(&declared_packages, installed)
            .into_iter()
            .filter(|name| !claimed.contains(name))
            .collect();
        statuses.push(RemoveComponentStatus {
            name: component.name.clone(),
            category: component.category.clone(),
            enabled: state.is_remove_enabled(component),
            declared_packages,
            installed_packages,
        });
    }
    Ok(statuses)
}

/// Inspect active `type = "remove"` components for the current profile and report
/// which of their declared packages are currently installed (and unclaimed by an
/// installed `type = "install"` component).
pub fn remove_component_statuses(
    manifest: &Manifest,
    state: &State,
    repo_path: &Path,
) -> Result<Vec<RemoveComponentStatus>> {
    if manifest.remove_components_for_profile(state.profile()).is_empty() {
        return Ok(Vec::new());
    }
    let installed = installed_package_names()?;
    build_remove_component_statuses(manifest, state, repo_path, &installed)
}

/// Return top-level explicitly installed packages (`pacman -Qettq`) that are not
/// declared by any currently installed Waysync component, sorted newest first.
pub fn unmanaged_explicit_packages(
    manifest: &Manifest,
    state: &State,
    repo_path: &Path,
) -> Result<Vec<UnmanagedPackage>> {
    let managed = claimed_installed_packages(manifest, state, repo_path);

    let explicit_leaves = query_pacman_list(&["-Qettq"], true)?;
    let candidates: Vec<String> = explicit_leaves
        .into_iter()
        .filter(|name| !managed.contains(name))
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let foreign: HashSet<String> = query_pacman_list(&["-Qmq"], true)?.into_iter().collect();

    let output = Command::new("pacman")
        .args(["-Qi", "--"])
        .args(&candidates)
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output()
        .context("Failed to inspect unmanaged packages with pacman -Qi")?;
    if !output.status.success() {
        bail!(
            "Could not inspect unmanaged packages: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let mut packages =
        parse_pacman_qi_blocks(&String::from_utf8_lossy(&output.stdout), &foreign);
    packages.sort_by(|a, b| {
        b.install_sort_key
            .cmp(&a.install_sort_key)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(packages)
}

/// Prompt and remove currently orphaned packages (`pacman -Qdtq` → `sudo pacman -Rns`).
pub fn remove_orphan_packages() -> Result<()> {
    let orphans = orphan_package_names()?;
    if orphans.is_empty() {
        println!("  No orphan packages found.");
        return Ok(());
    }
    println!(
        "  Orphan packages ({}): {}",
        orphans.len(),
        orphans.join(", ")
    );
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        crate::menu::normalize_cursor_keys();
        if !Confirm::new()
            .with_prompt(format!("Remove {} orphan package(s)?", orphans.len()))
            .default(true)
            .interact()?
        {
            println!("  Skipping orphan cleanup.");
            return Ok(());
        }
    }
    let mut automatic = vec![
        "pacman".to_string(),
        "-Rns".to_string(),
        "--noconfirm".to_string(),
        "--".to_string(),
    ];
    automatic.extend(orphans.clone());
    let mut interactive = vec!["pacman".to_string(), "-Rns".to_string(), "--".to_string()];
    interactive.extend(orphans);
    run_with_interactive_fallback(
        "orphan package cleanup",
        "sudo",
        &automatic,
        &interactive,
        None,
    )
}

/// Remove user-selected unmanaged packages (dependency-safe), then optionally clean orphans.
pub fn cleanup_unmanaged_packages(selected: &[String], clean_orphans: bool) -> Result<()> {
    if !selected.is_empty() {
        uninstall_package_names(selected)?;
    }
    if clean_orphans {
        remove_orphan_packages()?;
    }
    Ok(())
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;

    #[test]
    fn parses_pacman_qi_blocks_and_install_dates() {
        let sample = "\
Name            : brave-origin-bin
Version         : 1.80.1-1
Description     : Web browser
Installed Size  : 320.50 MiB
Install Date    : Sat Dec 19 20:53:12 2026

Name            : base
Version         : 3-2
Description     : Minimal package set
Installed Size  : 0.00 B
Install Date    : Thu Dec 10 08:00:00 2026
";
        let foreign: HashSet<String> = ["brave-origin-bin".into()].into_iter().collect();
        let mut pkgs = parse_pacman_qi_blocks(sample, &foreign);
        pkgs.sort_by_key(|a| std::cmp::Reverse(a.install_sort_key));

        assert_eq!(pkgs.len(), 2);
        assert_eq!(pkgs[0].name, "brave-origin-bin");
        assert_eq!(pkgs[0].install_date, "2026-12-19");
        assert!(pkgs[0].foreign);
        assert!(!pkgs[0].system_core);

        assert_eq!(pkgs[1].name, "base");
        assert_eq!(pkgs[1].install_date, "2026-12-10");
        assert!(!pkgs[1].foreign);
        assert!(pkgs[1].system_core);
        assert!(pkgs[0].install_sort_key > pkgs[1].install_sort_key);
    }

    #[test]
    fn remove_component_statuses_default_enabled_and_exclude_claimed_packages() {
        let (_root, config) = crate::test_support::fixture();
        let manifest: Manifest = toml::from_str(
            r#"
            [[components]]
            name = "keep"
            packages = ["shared-pkg"]

            [[components]]
            name = "bloat"
            category = "system"
            type = "remove"
            packages = ["bloat-a", "bloat-b", "shared-pkg", "not-installed"]

            [[components]]
            name = "disabled-bloat"
            type = "remove"
            packages = ["extra-bloat"]
            "#,
        )
        .unwrap();
        let mut state = State::default();
        state.components.insert("keep".into(), true);
        state.mark_installed("keep", true);
        state.components.insert("disabled-bloat".into(), false);

        let installed: HashSet<String> = ["bloat-a", "bloat-b-git", "shared-pkg", "extra-bloat"]
            .into_iter()
            .map(String::from)
            .collect();

        let statuses =
            build_remove_component_statuses(&manifest, &state, &config.repo_dir, &installed)
                .unwrap();

        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].name, "bloat");
        assert_eq!(statuses[0].category.as_deref(), Some("system"));
        assert!(statuses[0].enabled);
        assert_eq!(statuses[0].installed_packages, vec!["bloat-a", "bloat-b-git"]);

        assert_eq!(statuses[1].name, "disabled-bloat");
        assert!(!statuses[1].enabled);
        assert_eq!(statuses[1].installed_packages, vec!["extra-bloat"]);
    }
}
