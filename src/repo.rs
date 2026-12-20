use std::io::IsTerminal;
use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};
use dialoguer::{Confirm, Input};

use crate::config::AppConfig;
use crate::manifest::Manifest;
use crate::state::State;

#[derive(Default)]
pub struct PushOptions<'a> {
    pub message: Option<&'a str>,
    pub yes: bool,
    pub update: bool,
}

/// Clone a git repository to the given path.
pub fn clone_repo(url: &str, path: &Path) -> Result<()> {
    println!("Cloning {} ...", url);
    if path.exists() {
        bail!("Repository already exists at {}", path.display());
    }
    let status = Command::new("git")
        .args(["clone", "--", url])
        .arg(path)
        .status()
        .context("Failed to run git clone")?;
    if !status.success() {
        bail!("git clone failed for {}", url);
    }
    Ok(())
}

/// Pull the latest changes in a generic git repository.
pub fn pull_repo(path: &Path) -> Result<()> {
    println!("Updating repository at {} ...", path.display());

    pull_fast_forward(path)
}

pub fn ensure_repo_root(path: &Path) -> Result<()> {
    // Git otherwise walks upward and can accidentally pull an enclosing checkout.
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(path)
        .output()?;
    if !output.status.success()
        || Path::new(String::from_utf8_lossy(&output.stdout).trim()).canonicalize()?
            != path.canonicalize()?
    {
        bail!(
            "Destination is not a Git repository root: {}",
            path.display()
        );
    }
    Ok(())
}

fn pull_fast_forward(path: &Path) -> Result<()> {
    ensure_repo_root(path)?;
    let status = Command::new("git")
        .args(["pull", "--ff-only"])
        .current_dir(path)
        .status()
        .context("Failed to run git pull")?;
    if !status.success() {
        bail!("git pull failed at {}", path.display());
    }
    Ok(())
}

fn current_branch(path: &Path) -> Result<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(path)
        .output()
        .context("Failed to inspect current Git branch")?;
    if !output.status.success() {
        bail!("Failed to determine current Git branch at {}", path.display());
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if branch.is_empty() || branch == "HEAD" {
        bail!(
            "Authoring checkout at {} is on a detached HEAD; checkout a branch before pushing",
            path.display()
        );
    }
    Ok(branch)
}

fn working_tree_status(path: &Path) -> Result<String> {
    let output = Command::new("git")
        .args(["status", "--short"])
        .current_dir(path)
        .output()
        .context("Failed to run git status")?;
    if !output.status.success() {
        bail!("git status failed at {}", path.display());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn ahead_count(path: &Path) -> Result<Option<usize>> {
    let output = Command::new("git")
        .args(["rev-list", "--count", "@{u}..HEAD"])
        .current_dir(path)
        .output()
        .context("Failed to inspect unpushed commits")?;
    if !output.status.success() {
        return Ok(None);
    }
    let count = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<usize>()
        .context("Unexpected output from git rev-list")?;
    Ok(Some(count))
}

/// Review status, commit changes, and push an authoring dotfiles checkout.
/// Returns `Ok(true)` if the managed repository checkout was also refreshed.
pub fn commit_and_push(
    config: &AppConfig,
    state: &mut State,
    checkout: Option<&Path>,
    options: PushOptions<'_>,
) -> Result<bool> {
    let checkout = checkout
        .or(state.working_repo.as_deref())
        .context(
            "Choose an authoring checkout: waysync push --repo ~/Projects/dotfiles (the path is remembered)",
        )?;
    let root = checkout
        .canonicalize()
        .with_context(|| format!("Cannot open authoring checkout: {}", checkout.display()))?;
    ensure_repo_root(&root)?;
    if !root.join("manifest.toml").is_file() {
        bail!(
            "Authoring checkout does not contain manifest.toml: {}",
            root.display()
        );
    }

    state.working_repo = Some(root.clone());
    state.save(&config.state_file)?;

    let branch = current_branch(&root)?;
    let status = working_tree_status(&root)?;
    let ahead = ahead_count(&root)?;

    if status.trim().is_empty() && ahead == Some(0) {
        println!("Nothing to commit or push ({}).", root.display());
        return Ok(false);
    }

    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut committed = false;

    if !status.trim().is_empty() {
        println!("Authoring checkout: {} ({})", root.display(), branch);
        print!("{status}");
        let message = match options.message {
            Some(msg) => {
                let trimmed = msg.trim();
                if trimmed.is_empty() {
                    bail!("Commit message cannot be empty");
                }
                trimmed.to_string()
            }
            None => {
                if !interactive {
                    bail!(
                        "Uncommitted changes present; pass -m <message> to commit without a terminal"
                    );
                }
                crate::menu::normalize_cursor_keys();
                let input = Input::<String>::new()
                    .with_prompt("Commit message (leave empty to cancel)")
                    .allow_empty(true)
                    .interact_text()?;
                let trimmed = input.trim();
                if trimmed.is_empty() {
                    println!("Commit cancelled.");
                    return Ok(false);
                }
                trimmed.to_string()
            }
        };

        let add_status = Command::new("git")
            .args(["add", "-A"])
            .current_dir(&root)
            .status()
            .context("Failed to run git add")?;
        if !add_status.success() {
            bail!("git add failed at {}", root.display());
        }

        let commit_status = Command::new("git")
            .args(["commit", "-m", &message])
            .current_dir(&root)
            .status()
            .context("Failed to run git commit")?;
        if !commit_status.success() {
            bail!("git commit failed at {}", root.display());
        }
        committed = true;
    }

    let ahead_after = ahead_count(&root)?;
    if ahead_after == Some(0) {
        println!("Nothing to push ({}).", root.display());
        return Ok(false);
    }

    if !committed {
        match ahead_after {
            Some(n) => println!(
                "{} unpushed commit{} on {} ({}).",
                n,
                if n == 1 { "" } else { "s" },
                branch,
                root.display()
            ),
            None => println!(
                "Branch '{}' has no upstream yet ({}).",
                branch,
                root.display()
            ),
        }
    }

    let should_push = if options.yes {
        true
    } else if interactive {
        crate::menu::normalize_cursor_keys();
        Confirm::new()
            .with_prompt(format!("Push '{}' to remote?", branch))
            .default(true)
            .interact()?
    } else {
        bail!("Pass --yes to push without an interactive terminal");
    };

    if !should_push {
        println!("Push skipped.");
        return Ok(false);
    }

    let push_status = if ahead_after.is_some() {
        Command::new("git")
            .arg("push")
            .current_dir(&root)
            .status()
            .context("Failed to run git push")?
    } else {
        Command::new("git")
            .args(["push", "-u", "origin", &branch])
            .current_dir(&root)
            .status()
            .context("Failed to run git push")?
    };
    if !push_status.success() {
        bail!("git push failed at {}", root.display());
    }
    println!("Pushed '{}' from {}.", branch, root.display());

    let separate_managed = config.repo_dir.exists()
        && config.repo_dir.canonicalize().ok().as_deref() != Some(root.as_path());
    if separate_managed {
        let should_update = if options.update {
            true
        } else if interactive && !options.yes {
            crate::menu::normalize_cursor_keys();
            Confirm::new()
                .with_prompt("Pull pushed changes into managed checkout now?")
                .default(true)
                .interact()?
        } else {
            false
        };
        if should_update {
            pull_repo(&config.repo_dir)?;
            Manifest::load(&config.manifest_path())?;
            println!("Managed repository updated.");
            return Ok(true);
        }
        println!("Run 'waysync update' to refresh the managed checkout.");
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Waysync Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Waysync Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn setup_repos() -> (tempfile::TempDir, AppConfig, State, std::path::PathBuf, std::path::PathBuf) {
        let root = tempdir().unwrap();
        let remote = root.path().join("remote.git");
        let working = root.path().join("working");
        let managed = root.path().join("managed");
        let state_dir = root.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();

        git(root.path(), &["init", "--bare", remote.to_str().unwrap()]);
        git(
            root.path(),
            &["clone", remote.to_str().unwrap(), working.to_str().unwrap()],
        );
        git(&working, &["config", "user.name", "Waysync Test"]);
        git(&working, &["config", "user.email", "test@example.com"]);
        fs::write(working.join("manifest.toml"), "[[components]]\nname = \"base\"\n").unwrap();
        git(&working, &["add", "-A"]);
        git(&working, &["commit", "-m", "Initial commit"]);
        let branch = git(&working, &["rev-parse", "--abbrev-ref", "HEAD"]);
        git(&working, &["push", "-u", "origin", &branch]);

        git(
            root.path(),
            &["clone", remote.to_str().unwrap(), managed.to_str().unwrap()],
        );

        let config = AppConfig {
            repo_dir: managed,
            data_dir: root.path().join("data"),
            state_dir: state_dir.clone(),
            state_file: state_dir.join("state.toml"),
        };
        let state = State::default();
        (root, config, state, working, remote)
    }

    #[test]
    fn commit_and_push_commits_pushes_and_refreshes_managed_checkout() {
        let (_tmp, config, mut state, working, remote) = setup_repos();
        fs::create_dir_all(working.join("dotfiles")).unwrap();
        fs::write(working.join("dotfiles/hello"), "world\n").unwrap();

        let refreshed = commit_and_push(
            &config,
            &mut state,
            Some(&working),
            PushOptions {
                message: Some("Add hello dotfile"),
                yes: true,
                update: true,
            },
        )
        .unwrap();

        assert!(refreshed);
        assert_eq!(state.working_repo, Some(working.canonicalize().unwrap()));
        assert_eq!(working_tree_status(&working).unwrap().trim(), "");
        assert_eq!(ahead_count(&working).unwrap(), Some(0));
        assert_eq!(
            fs::read_to_string(config.repo_dir.join("dotfiles/hello")).unwrap(),
            "world\n"
        );
        assert_eq!(
            git(&remote, &["log", "-1", "--pretty=%s"]),
            "Add hello dotfile"
        );
    }

    #[test]
    fn commit_and_push_pushes_existing_unpushed_commit_and_noops_when_clean() {
        let (_tmp, config, mut state, working, remote) = setup_repos();
        fs::create_dir_all(working.join("dotfiles")).unwrap();
        fs::write(working.join("dotfiles/note"), "one\n").unwrap();
        git(&working, &["add", "-A"]);
        git(&working, &["commit", "-m", "Local commit"]);

        let refreshed = commit_and_push(
            &config,
            &mut state,
            Some(&working),
            PushOptions {
                message: None,
                yes: true,
                update: false,
            },
        )
        .unwrap();
        assert!(!refreshed);
        assert_eq!(git(&remote, &["log", "-1", "--pretty=%s"]), "Local commit");

        // Second run with remembered working_repo and clean state is a no-op.
        let refreshed_again = commit_and_push(
            &config,
            &mut state,
            None,
            PushOptions {
                message: None,
                yes: true,
                update: false,
            },
        )
        .unwrap();
        assert!(!refreshed_again);
    }

    #[test]
    fn commit_and_push_rejects_empty_message_and_non_manifest_repo() {
        let (_tmp, config, mut state, working, _remote) = setup_repos();
        fs::write(working.join("manifest.toml"), "[[components]]\nname = \"changed\"\n").unwrap();

        let err = commit_and_push(
            &config,
            &mut state,
            Some(&working),
            PushOptions {
                message: Some("   "),
                yes: true,
                update: false,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("empty"));

        let other = tempdir().unwrap();
        git(other.path(), &["init"]);
        let err = commit_and_push(
            &config,
            &mut state,
            Some(other.path()),
            PushOptions {
                message: Some("msg"),
                yes: true,
                update: false,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("manifest.toml"));
    }
}
