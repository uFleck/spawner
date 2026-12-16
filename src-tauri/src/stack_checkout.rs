use crate::discovery::no_window;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use tauri::Url;

pub fn clone_default(
    target: &Path,
    source: Option<&Path>,
    remote: Option<&str>,
) -> Result<(), String> {
    let mut git = Command::new("git");
    git.args(["clone", "--quiet"]).env("GIT_TERMINAL_PROMPT", "0");
    let url = remote.map(remote_url).transpose()?;
    if let Some(url) = &url {
        git.arg("--").arg(url);
    } else if let Some(source) = source {
        let branch = local_default_branch(source)?;
        git.args(["--branch", &branch, "--"]).arg(source);
    } else {
        return Err("Enter a Git URL for this repository".into());
    }

    match fs::symlink_metadata(target) {
        Ok(_) => return Err(format!("{} already exists", target.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Cannot check {}: {error}", target.display())),
    }
    git.arg(target);
    no_window(&mut git);
    let result = git
        .output()
        .map_err(|error| format!("Cannot run git: {error}"))?;
    if result.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&result.stderr);
    let detail = match url {
        Some(url) => detail.replace(&url, "<remote>"),
        None => detail.into_owned(),
    };
    Err(format!("Git clone failed: {}", detail.trim()))
}

fn local_default_branch(source: &Path) -> Result<String, String> {
    let git = |args: &[&str]| {
        let mut command = Command::new("git");
        command.current_dir(source).args(args);
        no_window(&mut command);
        command
            .output()
            .map_err(|error| format!("Cannot run git: {error}"))
    };
    let remote_head = git(&["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])?;
    let head = String::from_utf8_lossy(&remote_head.stdout);
    let remote_branch = remote_head
        .status
        .success()
        .then(|| head.trim().strip_prefix("refs/remotes/origin/"))
        .flatten();
    for branch in remote_branch.into_iter().chain(["main", "master"]) {
        let reference = format!("refs/heads/{branch}");
        if git(&["show-ref", "--verify", "--quiet", "--", &reference])?
            .status
            .success()
        {
            return Ok(branch.to_owned());
        }
    }
    Err(format!(
        "Cannot find the default branch in {}. Enter the Git URL to clone it from the remote.",
        source.display()
    ))
}

fn remote_url(input: &str) -> Result<String, String> {
    let invalid = || "Enter an HTTPS or SSH Git URL without embedded credentials".to_owned();
    let input = input.trim();
    if input.starts_with('-')
        || input.contains('\\')
        || input.chars().any(char::is_whitespace)
        || input.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    let scp = !input.contains("://");
    let url = if scp {
        let (host, path) = input.split_once(':').ok_or_else(invalid)?;
        if host.len() < 2 || host.contains('/') || path.starts_with(':') {
            return Err(invalid());
        }
        Url::parse(&format!("ssh://{host}/{path}"))
    } else {
        Url::parse(input)
    }
    .map_err(|_| invalid())?;
    let valid_host = url
        .host_str()
        .is_some_and(|host| !host.starts_with('-') && !host.contains('%'));
    if !matches!(url.scheme(), "https" | "ssh")
        || !valid_host
        || url.path().trim_matches('/').is_empty()
        || url.password().is_some()
        || (url.scheme() == "https" && !url.username().is_empty())
        || url.username().starts_with('-')
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    Ok(if scp { input.to_owned() } else { url.into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, git};

    #[test]
    fn clones_the_default_branch_from_a_linked_checkout_without_switching_it() {
        let tmp = TempDir::new("checkout-local");
        let repo = tmp.dir("repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        tmp.file("repo/default.txt", "shared");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "main"]);
        git(&repo, &["branch", "trunk"]);
        git(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        );
        let task = tmp.path().join("task");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "task",
                task.to_str().unwrap(),
            ],
        );
        let personal = tmp.file("task/local.txt", "local");

        let target = tmp.path().join("shared");
        clone_default(&target, Some(&task), None).unwrap();
        assert_eq!(
            fs::read_to_string(target.join(".git/HEAD")).unwrap().trim(),
            "ref: refs/heads/trunk"
        );
        assert_eq!(
            fs::read_to_string(target.join("default.txt")).unwrap(),
            "shared"
        );
        assert!(!target.join("local.txt").exists());
        assert_eq!(fs::read_to_string(personal).unwrap(), "local");
        assert_eq!(
            fs::read_to_string(repo.join(".git/HEAD")).unwrap().trim(),
            "ref: refs/heads/main"
        );

        let marker = tmp.file("shared/keep.txt", "keep");
        assert!(
            clone_default(&target, Some(&task), None)
                .unwrap_err()
                .contains("already exists")
        );
        assert_eq!(fs::read_to_string(marker).unwrap(), "keep");
    }

    #[test]
    fn accepts_network_git_urls_without_credentials() {
        for input in [
            "https://host/owner/repo.git",
            "ssh://git@host:22/owner/repo.git",
            "git@host:owner/repo.git",
        ] {
            assert_eq!(remote_url(input).unwrap(), input);
        }
        for input in [
            "",
            "-oProxyCommand=calc",
            "ext::cmd",
            "file:///tmp/repo",
            "C:/repo",
            "https://name:secret@host/repo.git",
            "https://name@host/repo.git",
            "ssh://git@-host/path",
            "https://host/repo?token=secret",
            "host::repo",
            "git@host:",
            "https://host/",
        ] {
            assert!(remote_url(input).is_err(), "{input}");
        }
    }
}
