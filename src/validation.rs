use std::collections::HashSet;
use std::path::Path;

use anyhow::{bail, Result};

use crate::config::AppConfig;
use crate::manifest::Manifest;
use crate::profile::{Device, Profile};
use crate::state::State;

/// Find fields Serde would otherwise silently ignore, especially misplaced hooks.
pub fn unknown_fields(content: &str) -> Result<Vec<String>> {
    let document: toml::Value = content.parse()?;
    let mut warnings = Vec::new();
    fn inspect(value: &toml::Value, known: &[&str], location: &str, warnings: &mut Vec<String>) {
        if let Some(table) = value.as_table() {
            for key in table.keys().filter(|key| !known.contains(&key.as_str())) {
                warnings.push(format!(
                    "{location}.{key} is ignored.{}",
                    if matches!(key.as_str(), "post_install" | "post_deploy" | "post_reinstall") {
                        " Move hooks before the first [[components.files]] table."
                    } else {
                        " Check the field name."
                    }
                ));
            }
        }
    }
    inspect(
        &document,
        &["environments", "shells", "components", "include"],
        "manifest",
        &mut warnings,
    );
    for key in ["environments", "shells"] {
        if let Some(config) = document.get(key) {
            inspect(config, &["available"], key, &mut warnings);
        }
    }
    if let Some(components) = document
        .get("components")
        .and_then(|value| value.as_array())
    {
        for (index, component) in components.iter().enumerate() {
            let location = format!(
                "components[{}] ({})",
                index + 1,
                component
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unnamed")
            );
            inspect(
                component,
                &[
                    "name",
                    "category",
                    "type",
                    "default",
                    "ask",
                    "environments",
                    "environment",
                    "shell",
                    "devices",
                    "packages",
                    "files",
                    "post_install",
                    "post_deploy",
                    "post_reinstall",
                ],
                &location,
                &mut warnings,
            );
            if let Some(files) = component.get("files").and_then(|v| v.as_array()) {
                for (index, file) in files.iter().enumerate() {
                    inspect(
                        file,
                        &[
                            "src",
                            "dest",
                            "sudo",
                            "check",
                            "environments",
                            "environment",
                            "shell",
                            "devices",
                        ],
                        &format!("{location}.files[{}]", index + 1),
                        &mut warnings,
                    );
                }
            }
            for hook_type in ["post_install", "post_deploy", "post_reinstall"] {
                if let Some(hooks) = component.get(hook_type).and_then(|v| v.as_array()) {
                    for hook in hooks {
                        inspect(
                            hook,
                            &["cmd", "environments", "environment", "shell", "devices"],
                            &format!("{location}.{hook_type}"),
                            &mut warnings,
                        );
                    }
                }
            }
        }
    }
    Ok(warnings)
}

pub fn check(config: &AppConfig, checkout: Option<&Path>, all: bool) -> Result<()> {
    let override_config;
    let config = if let Some(checkout) = checkout {
        override_config = AppConfig {
            repo_dir: checkout.canonicalize()?,
            state_file: config.state_file.clone(),
            state_dir: config.state_dir.clone(),
            data_dir: config.data_dir.clone(),
        };
        &override_config
    } else {
        config
    };
    let manifest = Manifest::load(&config.manifest_path())?;
    let mut warnings = Vec::new();
    for (path, content) in Manifest::documents(&config.manifest_path())? {
        warnings.extend(
            unknown_fields(&content)?
                .into_iter()
                .map(|warning| format!("{}: {warning}", path.display())),
        );
    }
    for warning in &warnings {
        println!("Warning: {warning}");
    }
    let state = if checkout.is_none() {
        State::load(&config.state_file)?
    } else {
        State::default()
    };
    let mut profiles = vec![state.profile()];
    if all {
        profiles.clear();
        for environment in
            std::iter::once(None).chain(manifest.available_environments().into_iter().map(Some))
        {
            for device in [None, Some(Device::Desktop), Some(Device::Laptop)] {
                profiles.push(Profile {
                    environment,
                    device,
                });
            }
        }
    }
    let mut failures = 0;
    for profile in profiles {
        println!(
            "Checking environment={}, device={}",
            profile.environment.unwrap_or("none"),
            profile
                .device
                .map(|device| device.to_string())
                .unwrap_or_else(|| "none".into())
        );
        let components = manifest.components_for_profile(profile);
        // Check all visible components, including optional ones, without executing recipes.
        let mut valid_names = HashSet::new();
        for component in &components {
            if let Err(error) = crate::deploy::preflight(
                &manifest,
                config,
                profile,
                &HashSet::from([component.name.as_str()]),
            ) {
                println!("  Error: {error:#}");
                failures += 1;
            } else {
                valid_names.insert(component.name.as_str());
            }
        }
        // Only compare components that resolved successfully to avoid hiding collisions.
        if let Err(error) = crate::deploy::preflight(&manifest, config, profile, &valid_names) {
            if error.to_string().starts_with("Conflicting destinations") {
                println!("  Error: {error:#}");
                failures += 1;
            }
        }
        for component in manifest.remove_components_for_profile(profile) {
            for spec in &component.packages {
                if let Some(name) = spec.strip_prefix("local:") {
                    let recipe = config.repo_dir.join("packages").join(name).join("PKGBUILD");
                    if !recipe.is_file() {
                        println!("  Error: Missing local PKGBUILD: {}", recipe.display());
                        failures += 1;
                    }
                }
            }
        }
    }
    println!(
        "{} components; {} ignored field(s); {} validation error(s).",
        manifest.components.len(),
        warnings.len(),
        failures
    );
    if failures > 0 || !warnings.is_empty() {
        bail!("Configuration check found issues; see diagnostics above");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misplaced_hooks_and_typos_produce_actionable_diagnostics() {
        let warnings = unknown_fields(
            r#"
            [[components]]
            name = "plugins"
            defualt = true
            [[components.files]]
            src = "repo:owner/project"
            dest = "~/project"
            post_deploy = ["reload"]
            post_reinstall = ["restart"]
        "#,
        )
        .unwrap();
        assert_eq!(warnings.len(), 3);
        assert!(warnings.iter().any(|warning| warning.contains("defualt")));
        assert_eq!(
            warnings
                .iter()
                .filter(|warning| warning.contains("Move hooks before"))
                .count(),
            2
        );
    }

    #[test]
    fn component_type_field_produces_no_unknown_field_warnings() {
        let warnings = unknown_fields(
            r#"
            [[components]]
            name = "bloat"
            type = "remove"
            packages = ["unwanted"]
        "#,
        )
        .unwrap();
        assert!(warnings.is_empty(), "Unexpected warnings: {warnings:?}");
    }

    #[test]
    fn check_still_reports_collisions_when_another_component_has_a_missing_source() {
        let (root, config) = crate::test_support::fixture();
        crate::test_support::write(config.dotfiles_dir().join("ok"), "ok");
        let dest = root.path().join("shared-dest");
        crate::test_support::write(
            config.manifest_path(),
            &format!(
                r#"
                [[components]]
                name = "broken"
                [[components.files]]
                src = "missing"
                dest = "{}"
                [[components]]
                name = "first"
                [[components.files]]
                src = "ok"
                dest = "{}"
                [[components]]
                name = "second"
                [[components.files]]
                src = "ok"
                dest = "{}"
                "#,
                root.path().join("broken-dest").display(),
                dest.display(),
                dest.display(),
            ),
        );
        // Both the missing source AND the destination collision between valid components must be checked.
        let valid_only = HashSet::from(["first", "second"]);
        assert!(crate::deploy::preflight(
            &Manifest::load(&config.manifest_path()).unwrap(),
            &config,
            Profile::default(),
            &valid_only
        )
        .unwrap_err()
        .to_string()
        .starts_with("Conflicting destinations"));
        assert!(check(&config, None, false).is_err());
    }
}
