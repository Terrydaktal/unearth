use super::*;

pub(crate) fn parse_ls_colors() -> ColorSpec {
    fsx::colors::parse_ls_colors_value(&env::var("LS_COLORS").unwrap_or_default())
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn parse_ls_colors_value(spec: &str) -> ColorSpec {
    fsx::colors::parse_ls_colors_value(spec)
}

pub(crate) fn default_color_spec() -> ColorSpec {
    fsx::colors::default_color_spec()
}

#[derive(Default)]
pub(super) struct RenderFacts {
    pub(super) target_is_dir: bool,
    pub(super) executable: bool,
}

impl RenderFacts {
    pub(super) fn collect(
        res: &SearchResult,
        style: bool,
        classify: bool,
        colors: &ColorSpec,
    ) -> Self {
        Self::with_lookup(res, style, classify, colors, |follow| {
            let path = result_path(&res.path, res.path_encoded);
            if follow {
                fs::metadata(path).ok()
            } else {
                fs::symlink_metadata(path).ok()
            }
        })
    }

    fn with_lookup(
        res: &SearchResult,
        style: bool,
        classify: bool,
        colors: &ColorSpec,
        lookup: impl FnOnce(bool) -> Option<fs::Metadata>,
    ) -> Self {
        let has_exec = |metadata: &fs::Metadata| metadata.permissions().mode() & 0o111 != 0;
        if res.is_dir {
            return Self {
                target_is_dir: true,
                executable: false,
            };
        }
        if res.is_symlink {
            let link_color = colors.link_color();
            if !style || link_color != "target" {
                return Self::default();
            }
            let target = lookup(true);
            return Self {
                target_is_dir: target
                    .as_ref()
                    .or(res.metadata.as_ref())
                    .is_some_and(fs::Metadata::is_dir),
                executable: res
                    .metadata
                    .as_ref()
                    .or(target.as_ref())
                    .is_some_and(has_exec),
            };
        }
        // Indexed results omit mode bits. Read them once, only if a consumer
        // of this row needs them. Preserve the stored kind and the existing
        // treatment of special files when an indexed row has no metadata.
        let executable = if style || classify {
            match res.metadata.as_ref() {
                Some(metadata) => has_exec(metadata),
                None => lookup(false).as_ref().is_some_and(has_exec),
            }
        } else {
            false
        };
        Self {
            target_is_dir: false,
            executable,
        }
    }
}

#[cfg(all(test, feature = "index"))]
pub(crate) fn color_code_for_path<'a>(
    res: &SearchResult,
    colors: &'a ColorSpec,
) -> Option<&'a str> {
    color_with_facts(res, colors, &RenderFacts::collect(res, true, false, colors))
}

pub(super) fn color_with_facts<'a>(
    res: &SearchResult,
    colors: &'a ColorSpec,
    facts: &RenderFacts,
) -> Option<&'a str> {
    fsx::colors::color_code_for_path(
        &res.path,
        res.is_dir,
        res.is_symlink,
        facts.target_is_dir,
        facts.executable,
        colors,
    )
}

#[cfg(all(test, feature = "index"))]
pub(crate) fn decorator_for_res(res: &SearchResult) -> Option<char> {
    decorator_with_facts(
        res,
        &RenderFacts::collect(res, false, true, &default_color_spec()),
    )
}

pub(super) fn decorator_with_facts(res: &SearchResult, facts: &RenderFacts) -> Option<char> {
    if res.is_symlink {
        return Some('@');
    }
    if res.is_dir {
        return if res.path.ends_with('/') {
            None
        } else {
            Some('/')
        };
    }
    if let Some(m) = &res.metadata {
        let ft = m.file_type();
        if ft.is_fifo() {
            return Some('|');
        }
        if ft.is_socket() {
            return Some('=');
        }
    }
    facts.executable.then_some('*')
}

pub(crate) const MATCH_HIGHLIGHT_CODE: &str = "1;91";

pub(crate) fn compile_highlight_spec(
    patterns: &[(String, bool)],
    case_sensitive: bool,
) -> Result<HighlightSpec, String> {
    let mut prefix_rules = Vec::new();
    let mut leaf_rules = Vec::new();
    for (raw, full_path_match) in patterns {
        let re = RegexBuilder::new(raw)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|e| format!("Invalid regex: {}", e))?;
        if *full_path_match {
            prefix_rules.push(re.clone());
        }
        leaf_rules.push(re);
    }
    Ok(HighlightSpec {
        prefix_rules,
        leaf_rules,
    })
}

pub(crate) fn merge_match_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut merged = Vec::with_capacity(ranges.len());
    let mut current = ranges[0];
    for (start, end) in ranges.into_iter().skip(1) {
        if start <= current.1 {
            current.1 = current.1.max(end);
        } else {
            merged.push(current);
            current = (start, end);
        }
    }
    merged.push(current);
    merged
}

pub(crate) fn colorize_segment_with_highlights(
    text: &str,
    base_code: Option<&str>,
    rules: &[Regex],
) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut ranges = Vec::new();
    for re in rules {
        for m in re.find_iter(text) {
            ranges.push((m.start(), m.end()));
        }
    }
    let ranges = merge_match_ranges(ranges);
    if ranges.is_empty() {
        return match base_code {
            Some(code) => format!("\x1b[{}m{}\x1b[0m", code, text),
            None => text.to_string(),
        };
    }
    let mut out = String::with_capacity(text.len() + ranges.len() * 16);
    if let Some(code) = base_code {
        out.push_str("\x1b[");
        out.push_str(code);
        out.push('m');
    }
    let mut cursor = 0;
    for (start, end) in ranges {
        if start > cursor {
            out.push_str(&text[cursor..start]);
        }
        out.push_str("\x1b[");
        out.push_str(MATCH_HIGHLIGHT_CODE);
        out.push('m');
        out.push_str(&text[start..end]);
        out.push_str("\x1b[0m");
        if let Some(code) = base_code {
            out.push_str("\x1b[");
            out.push_str(code);
            out.push('m');
        }
        cursor = end;
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    out.push_str("\x1b[0m");
    out
}

#[cfg(test)]
mod render_fact_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn indexed_decoration_and_color_share_one_lookup_and_follow_only_target_links() {
        let fixture = tempfile::tempdir().unwrap();
        let script = fixture.path().join("script");
        fs::write(&script, b"").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let mut row = SearchResult {
            path: "script".into(),
            path_encoded: false,
            is_dir: false,
            is_symlink: false,
            metadata: None,
            indexed_activity_nanos: None,
            indexed_size: None,
        };
        let colors = parse_ls_colors_value("ex=32:fi=34:ln=36");
        let mut calls = 0;
        let facts = RenderFacts::with_lookup(&row, true, true, &colors, |follow| {
            assert!(!follow);
            calls += 1;
            Some(fs::symlink_metadata(&script).unwrap())
        });
        assert_eq!(decorator_with_facts(&row, &facts), Some('*'));
        assert_eq!(color_with_facts(&row, &colors, &facts), Some("32"));
        assert_eq!(calls, 1);
        RenderFacts::with_lookup(&row, false, false, &colors, |_| {
            panic!("plain output must not ask for metadata")
        });

        row.is_symlink = true;
        let facts = RenderFacts::with_lookup(&row, true, true, &colors, |_| {
            panic!("fixed link color must not follow the link")
        });
        assert_eq!(decorator_with_facts(&row, &facts), Some('@'));
        assert_eq!(color_with_facts(&row, &colors, &facts), Some("36"));
        let target_colors = parse_ls_colors_value("ln=target:di=35:fi=34");
        let facts = RenderFacts::with_lookup(&row, true, true, &target_colors, |follow| {
            assert!(follow);
            Some(fs::metadata(fixture.path()).unwrap())
        });
        assert_eq!(decorator_with_facts(&row, &facts), Some('@'));
        assert_eq!(color_with_facts(&row, &target_colors, &facts), Some("35"));
        let dangling = RenderFacts::with_lookup(&row, true, true, &target_colors, |_| None);
        assert_eq!(
            color_with_facts(&row, &target_colors, &dangling),
            Some("34")
        );
    }
}
