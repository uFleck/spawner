use crate::runner::Hub;
use crate::{roots, stack, stack_checkout};
use std::path::Path;
use std::sync::Arc;

pub async fn provide(
    hub: &Arc<Hub>,
    managed_dir: &Path,
    worktree: &str,
    repo: &str,
    remote: Option<&str>,
) -> Result<stack::StackOut, String> {
    let valid_name = Path::new(repo).file_name().is_some_and(|name| name == repo)
        && !repo.ends_with(['.', ' '])
        && !repo.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        && !repo.chars().any(char::is_control);
    if !valid_name {
        return Err(format!("{repo:?} is not a valid checkout folder name"));
    }
    let _provisioning = hub.providing_stack_checkout.lock().await;
    let groups = hub.ensure_scanned().await;
    let group =
        stack::find_group(&groups, worktree).ok_or_else(|| format!("No worktree {worktree:?}"))?;
    let current = stack::current(hub, &group.id)?;
    if !current
        .missing
        .iter()
        .any(|app| app.repo.eq_ignore_ascii_case(repo))
    {
        return Ok(current);
    }
    let workspace = &group.root_id;
    if hub.roots().iter().any(|root| {
        root.stack_checkout_for.as_ref() == Some(workspace)
            && roots::folder_name(&root.path).eq_ignore_ascii_case(repo)
            && Path::new(&root.path).exists()
    }) {
        return Err(format!(
            "The provided main checkout for {repo} does not contain the requested apps"
        ));
    }

    let source = std::iter::once(group)
        .chain(
            groups
                .iter()
                .filter(|owner| owner.root_id == *workspace && owner.id != group.id),
        )
        .flat_map(|owner| &owner.projects)
        .find(|project| {
            project.repo.eq_ignore_ascii_case(repo)
                && Path::new(&project.path).join(".git").exists()
        })
        .map(|project| project.path.clone());
    let remote = remote
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let directory = managed_dir.join(workspace_directory(workspace));
    let target = directory.join(repo);
    let ownership = directory.join(format!(".{repo}.workspace"));
    let clone_at = target.clone();
    let workspace_key = workspace.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if remote.is_none()
            && clone_at.join(".git").is_dir()
            && std::fs::read_to_string(&ownership)
                .as_deref()
                .is_ok_and(|key| key == workspace_key)
        {
            return Ok(());
        }
        std::fs::create_dir_all(directory)
            .map_err(|e| format!("Cannot create the main checkout folder: {e}"))?;
        stack_checkout::clone_default(
            &clone_at,
            source.as_deref().map(Path::new),
            remote.as_deref(),
        )?;
        std::fs::write(ownership, workspace_key)
            .map_err(|e| format!("Cannot record ownership of {}: {e}", clone_at.display()))
    })
    .await
    .map_err(|e| e.to_string())??;
    let label = format!("{repo} main checkout");
    hub.add_stack_checkout_root(&target.to_string_lossy(), label, workspace.clone())?;
    let groups = hub.rescan().await;
    let refreshed = groups
        .iter()
        .find(|candidate| {
            candidate.root_id == group.root_id
                && candidate
                    .projects
                    .iter()
                    .any(|p| group.projects.iter().any(|old| old.id == p.id))
        })
        .ok_or_else(|| {
            format!(
                "Spawner created {repo}'s main checkout, but {} is no longer in the scan",
                group.label
            )
        })?;
    stack::current(hub, &refreshed.id)
}

fn workspace_directory(workspace: &str) -> String {
    // FNV-1a keeps the directory name stable without using the workspace's path as a folder name.
    let hash = workspace
        .bytes()
        .fold(0xcbf29ce484222325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
    format!("{hash:016x}")
}
