#![forbid(unsafe_code)]
//! `#name` variable references in CAD expressions: search and whole-token rename.
//!
//! Shared by the client (Variables panel) and the node (`ClientRequest::RenameVariable`), so
//! both rewrite exactly the same tokens.

use inventia_math::StudioVariable;

use crate::FeatureNode;

pub fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Comparison used by the evaluator: case-insensitive, leading `#` ignored.
pub fn names_equal(a: &str, b: &str) -> bool {
    a.trim().trim_start_matches('#').eq_ignore_ascii_case(b.trim().trim_start_matches('#'))
}

/// Normalized name as stored (no `#`, trimmed).
pub fn clean_name(raw: &str) -> String {
    raw.trim().trim_start_matches('#').to_string()
}

/// Byte ranges `(start_of_hash, end)` of every `#ident` token outside block comments.
fn ref_spans(expr: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let bytes: Vec<(usize, char)> = expr.char_indices().collect();
    let mut i = 0;
    let mut depth = 0usize;
    while i < bytes.len() {
        let (pos, c) = bytes[i];
        let next = bytes.get(i + 1).map(|b| b.1);
        if c == '/' && next == Some('*') {
            depth += 1;
            i += 2;
            continue;
        }
        if depth > 0 {
            if c == '*' && next == Some('/') {
                depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if c == '#' {
            let mut j = i + 1;
            while j < bytes.len() && is_ident_char(bytes[j].1) {
                j += 1;
            }
            if j > i + 1 {
                let end = bytes.get(j).map(|b| b.0).unwrap_or(expr.len());
                out.push((pos, end));
            }
            i = j.max(i + 1);
            continue;
        }
        i += 1;
    }
    out
}

/// Names referenced with `#name` (without the `#`, in order, duplicates removed
/// case-insensitively).
pub fn find_references(expr: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (s, e) in ref_spans(expr) {
        let name = &expr[s + 1..e];
        if !out.iter().any(|n| names_equal(n, name)) {
            out.push(name.to_string());
        }
    }
    out
}

pub fn references(expr: &str, name: &str) -> bool {
    ref_spans(expr).into_iter().any(|(s, e)| names_equal(&expr[s + 1..e], name))
}

/// Rewrites every whole-token `#old` (case-insensitive) to `#new`. `#old_x` / `#older` are
/// different tokens and stay untouched.
pub fn rename_references(expr: &str, old: &str, new: &str) -> String {
    let new = clean_name(new);
    let mut out = String::with_capacity(expr.len() + 8);
    let mut last = 0;
    for (s, e) in ref_spans(expr) {
        if names_equal(&expr[s + 1..e], old) {
            out.push_str(&expr[last..s]);
            out.push('#');
            out.push_str(&new);
            last = e;
        }
    }
    out.push_str(&expr[last..]);
    out
}

/// Features whose expressions reference `#old`, rewritten to `#new` (only changed features are
/// returned).
pub fn rename_in_features(features: &[FeatureNode], old: &str, new: &str) -> Vec<FeatureNode> {
    let fix = |e: &mut Option<String>| -> bool {
        if let Some(s) = e.as_mut()
            && references(s, old)
        {
            *s = rename_references(s, old, new);
            return true;
        }
        false
    };
    let mut out = Vec::new();
    for f in features {
        let mut g = f.clone();
        let changed = match &mut g {
            FeatureNode::Extrude(e) => {
                let a = fix(&mut e.depth_expr);
                let b = fix(&mut e.offset_expr);
                a || b
            }
            FeatureNode::Plane(p) => fix(&mut p.offset_expr),
            FeatureNode::Sketch(s) => {
                let mut any = false;
                for c in &mut s.constraints {
                    if let inventia_math::SketchConstraint::Dimension { expression, .. } = c {
                        any |= fix(expression);
                    }
                }
                any
            }
            _ => false,
        };
        if changed {
            out.push(g);
        }
    }
    out
}

/// Renames variable `idx` and rewrites references in the other variables.
pub fn rename_in_variables(vars: &[StudioVariable], idx: usize, new: &str) -> Vec<StudioVariable> {
    let Some(old) = vars.get(idx).map(|v| v.name.clone()) else { return vars.to_vec() };
    vars.iter()
        .enumerate()
        .map(|(i, v)| {
            let mut v = v.clone();
            if i == idx {
                v.name = clean_name(new);
            }
            v.expression = rename_references(&v.expression, &old, new);
            v
        })
        .collect()
}


/// Every expression of `features` and `vars` with whole-token `#old` renamed to `#new`, and the
/// variable itself renamed. Returns `None` if no variable is named `old`.
pub fn rename_variable_everywhere(
    vars: &[StudioVariable],
    features: &[FeatureNode],
    old: &str,
    new: &str,
) -> Option<(Vec<StudioVariable>, Vec<FeatureNode>)> {
    let idx = vars.iter().position(|v| names_equal(&v.name, old))?;
    let new_vars = rename_in_variables(vars, idx, new);
    let changed = rename_in_features(features, old, new);
    let new_features = features
        .iter()
        .map(|f| changed.iter().find(|c| c.id() == f.id()).cloned().unwrap_or_else(|| f.clone()))
        .collect();
    Some((new_vars, new_features))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var(name: &str, expr: &str) -> StudioVariable {
        StudioVariable { name: name.into(), expression: expr.into(), value_mm: 0.0, is_angle: false, configurable: false }
    }

    #[test]
    fn rename_everywhere_is_whole_token_and_total() {
        let vars = vec![var("len", "10"), var("double", "#len*2"), var("len_x", "#len_x2")];
        let (v, f) = rename_variable_everywhere(&vars, &[], "LEN", "size").expect("renamed");
        assert_eq!(v[0].name, "size");
        assert_eq!(v[1].expression, "#size*2");
        assert_eq!(v[2].name, "len_x");
        assert!(f.is_empty());
        assert!(rename_variable_everywhere(&vars, &[], "nope", "x").is_none());
    }
}
