use super::*;

pub(crate) fn sql_like_from_wildcard(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    '%' | '_' | '\\' => {
                        out.push('\\');
                        out.push(next);
                    }
                    '*' => out.push('*'),
                    _ => {
                        out.push('\\');
                        out.push(next);
                    }
                }
            } else {
                out.push('\\');
            }
            continue;
        }
        match ch {
            '*' => out.push('%'),
            '%' | '_' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn fts_trigram_query(raw: &str) -> Option<String> {
    if raw.contains('*') || raw.contains('/') || is_wrapped_quote(raw) || raw.chars().count() < 3 {
        return None;
    }
    Some(format!("\"{}\"", raw.replace('"', "\"\"")))
}

pub(crate) fn sql_prefilter_for_term(
    raw: &str,
    regex_mode: bool,
    case_sensitive: bool,
    force_full: bool,
    field_expr: &str,
    fts_ready: bool,
) -> Option<(String, Vec<String>)> {
    // The final regex is authoritative. Encoded paths and slash shorthand
    // must be decoded/parsed before matching, so don't narrow them in SQLite.
    if regex_mode
        || case_sensitive
        || !raw.is_ascii()
        || raw.contains(['%', '\\', '/'])
        || raw.bytes().all(|b| b == b'*')
        || (force_full && is_wrapped_quote(raw))
    {
        return None;
    }
    // SQLite lower() is ASCII only. These two non-ASCII code points
    // participate in Unicode simple case folding of ASCII letters.
    let fold = |expr: &str| {
        let mut expr = expr.to_owned();
        if raw.contains(['k', 'K']) {
            expr = format!("replace({expr},'K','k')");
        }
        if raw.contains(['s', 'S']) {
            expr = format!("replace({expr},'ſ','s')");
        }
        expr
    };
    if is_wrapped_quote(raw) {
        let inner = raw[1..raw.len() - 1].to_ascii_lowercase();
        let field = fold(field_expr);
        return if inner.contains('*') {
            Some((
                format!("{field} LIKE ? ESCAPE '\\'"),
                vec![sql_like_from_wildcard(&inner)],
            ))
        } else {
            Some((format!("{field} = ?"), vec![inner]))
        };
    }
    // A glob against a path can span parent and basename. A required
    // literal run, unlike the whole glob, occurs wholly in one of the two.
    let needle = raw.split('*').max_by_key(|part| part.len())?;
    if fts_ready {
        if let Some(query) = fts_trigram_query(needle) {
            return if force_full {
                Some(("(e.name_id IN (SELECT rowid FROM strings_fts WHERE strings_fts MATCH ?) OR e.dir_id IN (SELECT rowid FROM dirs_fts WHERE dirs_fts MATCH ?))".to_string(),
                    vec![query.clone(),query]))
            } else {
                Some((
                    "e.name_id IN (SELECT rowid FROM strings_fts WHERE strings_fts MATCH ?)"
                        .to_string(),
                    vec![query],
                ))
            };
        }
    }
    let lowered = needle.to_ascii_lowercase();
    let name = fold("lower(value)");
    let condition = format!("e.name_id IN (SELECT id FROM strings WHERE instr({name}, ?) > 0)");
    if force_full {
        let path = fold("lower(path)");
        Some((
            format!(
                "({condition} OR e.dir_id IN (SELECT id FROM dirs WHERE instr({path}, ?) > 0))"
            ),
            vec![lowered.clone(), lowered],
        ))
    } else {
        Some((condition, vec![lowered]))
    }
}
