use super::*;

pub(crate) fn normalize_index_dir(path: &Path) -> String {
    let mut out = fsx::encode_lossless_path(path);
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

pub(super) fn split_index_entry_path(path: &str) -> Option<(&str, &str)> {
    let (parent, name) = path.rsplit_once('/')?;
    let parent = if parent.is_empty() { "/" } else { parent };
    (!name.is_empty()).then_some((parent, name))
}

pub(crate) fn normalize_index_root_path(root_raw: &Path) -> Result<String, String> {
    let expanded = expand_home_path_os(root_raw);
    if let Ok(canonical) = fs::canonicalize(&expanded) {
        return Ok(normalize_index_dir(&canonical));
    }
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        env::current_dir()
            .map_err(|e| e.to_string())?
            .join(expanded)
    };
    Ok(normalize_index_dir(&fsx::path::normalize_lexical(
        &absolute,
    )))
}

pub(super) fn expand_home_path_os(path: &Path) -> PathBuf {
    let Some(home) = env::var_os("HOME") else {
        return path.to_path_buf();
    };
    #[cfg(unix)]
    let bytes = path.as_os_str().as_bytes();
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().as_bytes();
    if bytes == b"~" {
        return PathBuf::from(home);
    }
    if let Some(rest) = bytes.strip_prefix(b"~/") {
        #[cfg(unix)]
        {
            let mut expanded = PathBuf::from(home);
            expanded.push(std::ffi::OsString::from_vec(rest.to_vec()));
            return expanded;
        }
        #[cfg(not(unix))]
        {
            return PathBuf::from(home).join(String::from_utf8_lossy(rest).as_ref());
        }
    }
    path.to_path_buf()
}

pub(crate) fn index_path_prefix(path: &str) -> String {
    if path == "/" {
        "/".to_string()
    } else {
        format!("{}/", path.trim_end_matches('/'))
    }
}

pub(crate) fn is_root_index_excluded_path(root_key: &str, path: &str) -> bool {
    is_unearth_internal_index_path(path) || (root_key == "/" && volatile_tree(Path::new(path)))
}
