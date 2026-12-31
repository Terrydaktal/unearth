use super::*;

/// Read once per polling cycle, so all roots and their identities refer to the
/// same namespace view. A remount on the same device still changes its ID.
#[cfg(target_os = "linux")]
pub(super) fn mount_snapshot(roots: &[RootState]) -> Result<BTreeMap<PathBuf, u64>, String> {
    let mounts =
        fsx::mount::MountTable::fresh().map_err(|err| format!("cannot read mount table: {err}"))?;
    let mut current = BTreeMap::new();
    for state in roots {
        let root = fs::canonicalize(&state.path).unwrap_or_else(|_| state.path.clone());
        let id = mounts
            .containing(&root)
            .ok_or_else(|| format!("missing mount for {}", root.display()))?
            .id;
        current.insert(root.clone(), id);
        for entry in mounts.entries() {
            let path = &entry.info.mount_point;
            if path != &root && path.starts_with(&root) && !volatile_tree(path) {
                current.insert(path.clone(), entry.id);
            }
        }
    }
    Ok(current)
}
