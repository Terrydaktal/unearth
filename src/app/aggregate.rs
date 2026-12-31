//! Aggregate a union of requested directory subtrees without rescanning overlaps.

use fsx::hierarchy::PathRequests;
use fsx::scan::forest::{measure, Measure};
use std::path::PathBuf;

pub(crate) fn live_directory_stats(
    paths: Vec<PathBuf>,
    threads: usize,
    incomplete: &mut bool,
) -> Vec<(PathBuf, (u64, u64))> {
    let requests = PathRequests::new(paths);
    let mut has_children = vec![false; requests.len()];
    requests.fold_children(|parent, _| has_children[parent] = true);
    let mut result = Vec::with_capacity(requests.len());
    let mounts = fsx::mount::MountTable::cached();
    let fresh = std::cell::OnceCell::new();
    let debug = std::env::var_os("UNEARTH_NTFS_DEBUG").is_some();
    // Only a disjoint request can be satisfied by one raw MFT total.
    let live = PathRequests::new(requests.paths().filter_map(|(id, path)| {
        if mounts.as_deref().is_some_and(|table| {
            !has_children[id]
                && requests.parent(id).is_none()
                && table
                    .containing(&fsx::path::full_path(path))
                    .is_some_and(|entry| entry.info.is_ntfs())
        }) {
            let Some(table) = fresh.get_or_init(|| fsx::mount::MountTable::fresh().ok()) else {
                return Some(path.to_owned());
            };
            match fsx::ntfs::logical_totals(path, table) {
                Ok(stats) => {
                    if debug {
                        eprintln!("unearth: NTFS MFT enabled for {}", path.display());
                    }
                    result.push((path.to_owned(), stats));
                    return None;
                }
                Err(err) if debug => eprintln!(
                    "unearth: NTFS MFT unavailable for {}: {err}",
                    path.display()
                ),
                Err(_) => {}
            }
        }
        Some(path.to_owned())
    }));
    let totals = measure(&live, Measure::Payload, |_| threads, |_, _| true);
    for (id, path) in live.paths() {
        let measured = &totals[id];
        *incomplete |= !measured.complete();
        if measured.total.overflowed {
            eprintln!("unearth: warning: filesystem aggregate overflowed u64 and was saturated");
        }
        result.push((
            path.to_owned(),
            (measured.total.logical_size, measured.total.files),
        ));
    }
    result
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
        let mut incomplete = false;
        let stats: HashMap<_, _> = live_directory_stats(
            vec![root.path().into(), nested.clone(), nested.clone()],
            4,
            &mut incomplete,
        )
        .into_iter()
        .collect();
        assert!(!incomplete);
        assert_eq!(stats[root.path()], (12, 2));
        assert_eq!(stats[&nested], (7, 1));
    }
}
