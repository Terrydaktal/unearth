//! Aggregate a union of requested directory subtrees without rescanning overlaps.

use super::filesystem::get_dir_stats_ntfs_mft;
use fsx::hierarchy::PathRequests;
use rayon::prelude::*;
use std::path::PathBuf;
use std::sync::Mutex;

pub(crate) fn live_directory_stats(paths: Vec<PathBuf>) -> Vec<(PathBuf, (u64, u64))> {
    if paths.is_empty() {
        return Vec::new();
    }
    let requests = PathRequests::new(paths);
    let totals = (0..requests.len())
        .map(|_| Mutex::new((0u64, 0u64)))
        .collect::<Vec<_>>();
    let mut has_children = vec![false; requests.len()];
    for (id, _) in requests.paths() {
        if let Some(parent) = requests.parent(id) {
            has_children[parent] = true;
        }
    }
    let roots: Vec<_> = requests
        .roots()
        .map(|(id, path)| (id, path.to_path_buf()))
        .collect();
    let single = roots.len() == 1;
    roots.into_par_iter().for_each(|(root_id, root)| {
        // Preserve the direct-MFT fast path for independent requests.
        if !has_children[root_id] {
            if let Ok(stats) = get_dir_stats_ntfs_mft(&root, true) {
                *totals[root_id].lock().unwrap() = stats;
                return;
            }
        }
        // Multiple independent roots are already distributed by Rayon.
        let threads = if single {
            rayon::current_num_threads()
        } else {
            1
        };
        fsx::discovery::adaptive_tasks(
            root,
            threads,
            |_| false,
            |dir, stack| {
                let Some(owner) = requests.owner(dir) else {
                    return;
                };
                let mut local = (0u64, 0u64);
                let _ = fsx::scan::walk::read_files(dir, true, stack, |_, bytes| {
                    local.1 = local.1.saturating_add(1);
                    local.0 = local.0.saturating_add(bytes.unwrap_or(0));
                });
                let mut total = totals[owner].lock().unwrap();
                total.0 = total.0.saturating_add(local.0);
                total.1 = total.1.saturating_add(local.1);
            },
        );
    });
    let mut totals: Vec<_> = totals.iter().map(|total| *total.lock().unwrap()).collect();
    requests.fold_children(|parent, child| {
        totals[parent].0 = totals[parent].0.saturating_add(totals[child].0);
        totals[parent].1 = totals[parent].1.saturating_add(totals[child].1);
    });
    if totals
        .iter()
        .any(|&(bytes, files)| bytes == u64::MAX || files == u64::MAX)
    {
        eprintln!("unearth: warning: filesystem aggregate overflowed u64 and was saturated");
    }
    requests
        .paths()
        .map(|(id, path)| (path.to_path_buf(), totals[id]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn nested_sizes_include_hidden_files_but_not_symlink_targets() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("target/nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.path().join("root-file"), b"12345").unwrap();
        std::fs::write(nested.join(".hidden"), b"1234567").unwrap();
        std::os::unix::fs::symlink(root.path(), nested.join("cycle")).unwrap();
        let stats: HashMap<_, _> =
            live_directory_stats(vec![root.path().into(), nested.clone(), nested.clone()])
                .into_iter()
                .collect();
        assert_eq!(stats[root.path()], (12, 2));
        assert_eq!(stats[&nested], (7, 1));
    }
}
