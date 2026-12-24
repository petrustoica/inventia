#![forbid(unsafe_code)]

//! Pure (egui-free) logic behind the Variables panel and the configuration editors:
//! identifier validation, `#name` reference search / rename rewriting, dependency-order
//! evaluation with error reporting (unknown variable, cycles, parse errors) and the
//! configuration-override merge / reset rules.
//!
//! Evaluation itself always goes through `inventia_math::eval_cad_expression`; this module only
//! orders the calls and classifies the failures.

use inventia_math::StudioVariable;
use inventia_protocol::{FeatureId, FeatureNode};

// `#name` reference handling is shared with the node (atomic `RenameVariable`).
pub use inventia_protocol::var_refs::{
    clean_name, find_references, names_equal, references, rename_in_features, rename_in_variables,
};

/// Names the expression evaluator would interpret as something else (units, functions,
/// constants, boolean literals). A variable with such a name would be shadowed when written
/// without `#`, so they are rejected up front.
const RESERVED: &[&str] = &[
    "mm", "cm", "m", "in", "inch", "inches", "ft", "feet", "mil", "mils", "deg", "degree", "degrees", "rad",
    "radian", "radians", "pi", "sin", "cos", "tan", "sqrt", "abs", "min", "max", "true", "false",
];

pub const MAX_NAME_LEN: usize = 48;

/// Validates a variable name typed by the user (with or without a leading `#`).
pub fn validate_identifier(raw: &str) -> Result<(), String> {
    let name = raw.trim().trim_start_matches('#');
    if name.is_empty() {
        return Err("Name is empty".into());
    }
    if name.chars().count() > MAX_NAME_LEN {
        return Err(format!("Name is longer than {MAX_NAME_LEN} characters"));
    }
    let first = name.chars().next().unwrap_or('_');
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err("Name must start with a letter or '_'".into());
    }
    if let Some(bad) = name.chars().find(|c| !(c.is_ascii_alphanumeric() || *c == '_')) {
        return Err(format!("'{bad}' is not allowed (letters, digits and '_' only)"));
    }
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(name)) {
        return Err(format!("'{name}' is reserved (unit, function or constant)"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Expression metadata (Boolean / Choice markers stored as block comments)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum VarKind {
    Length,
    Angle,
    Boolean,
    /// `(label, value expression)` pairs from `/*opts:Small=10mm,Large=20mm*/`.
    Choice(Vec<(String, String)>),
}

impl VarKind {
    pub fn label(&self) -> &'static str {
        match self {
            VarKind::Length => "Length",
            VarKind::Angle => "Angle",
            VarKind::Boolean => "Boolean",
            VarKind::Choice(_) => "Choice",
        }
    }
}

pub fn var_kind(v: &StudioVariable) -> VarKind {
    if v.expression.contains("/*bool*/") {
        VarKind::Boolean
    } else if v.expression.contains("/*opts:") {
        VarKind::Choice(parse_choices(&v.expression))
    } else if v.is_angle {
        VarKind::Angle
    } else {
        VarKind::Length
    }
}

pub fn parse_choices(expr: &str) -> Vec<(String, String)> {
    let Some(rest) = expr.split("/*opts:").nth(1) else { return Vec::new() };
    let body = rest.split("*/").next().unwrap_or("");
    body.split(',')
        .filter_map(|pair| {
            let mut p = pair.splitn(2, '=');
            let label = p.next()?.trim();
            let value = p.next()?.trim();
            (!label.is_empty() && !value.is_empty()).then(|| (label.to_string(), value.to_string()))
        })
        .collect()
}

pub fn format_choices(choices: &[(String, String)]) -> String {
    choices.iter().map(|(l, v)| format!("{l}={v}")).collect::<Vec<_>>().join(", ")
}

/// The editable part of an expression (everything before the first metadata comment).
pub fn base_expression(expr: &str) -> &str {
    match expr.find("/*") {
        Some(i) => expr[..i].trim(),
        None => expr.trim(),
    }
}

/// Metadata suffix (`/*bool*/`, `/*opts:...*/`) or "".
pub fn metadata_suffix(expr: &str) -> &str {
    match expr.find("/*") {
        Some(i) => &expr[i..],
        None => "",
    }
}

/// Replaces the editable part, keeping metadata comments.
pub fn with_base(expr: &str, new_base: &str) -> String {
    let suffix = metadata_suffix(expr);
    if suffix.is_empty() { new_base.trim().to_string() } else { format!("{} {}", new_base.trim(), suffix) }
}

/// Converts an expression to another kind, keeping the current value where sensible.
pub fn convert_kind(v: &StudioVariable, kind: &VarKind) -> StudioVariable {
    let mut out = v.clone();
    let base = base_expression(&v.expression).to_string();
    match kind {
        VarKind::Length | VarKind::Angle => {
            out.is_angle = matches!(kind, VarKind::Angle);
            out.expression = if base.is_empty() { if out.is_angle { "0 deg".into() } else { "10 mm".into() } } else { base };
        }
        VarKind::Boolean => {
            out.is_angle = false;
            let on = v.value_mm > 0.5 || base.eq_ignore_ascii_case("true");
            out.expression = format!("{} /*bool*/", if on { "1" } else { "0" });
        }
        VarKind::Choice(choices) => {
            let choices = if choices.is_empty() {
                vec![("Small".into(), "10mm".into()), ("Medium".into(), "20mm".into()), ("Large".into(), "30mm".into())]
            } else {
                choices.clone()
            };
            let base = if base.is_empty() { choices[0].1.clone() } else { base };
            out.expression = format!("{base} /*opts:{}*/", format_choices(&choices).replace(", ", ","));
        }
    }
    out
}

/// Replaces the choice list of a Choice expression.
pub fn set_choices(expr: &str, choices: &[(String, String)]) -> String {
    let base = base_expression(expr);
    format!("{base} /*opts:{}*/", format_choices(choices).replace(", ", ","))
}

// ---------------------------------------------------------------------------------------------
// Reference search and rename
// ---------------------------------------------------------------------------------------------

/// One expression stored on a feature.
#[derive(Clone, Debug, PartialEq)]
pub struct FeatureExprSite {
    pub feature_id: FeatureId,
    pub feature_name: String,
    pub field: String,
    pub expr: String,
}

/// Every expression string stored on the given features (extrude depth / offset, plane
/// offset, sketch dimensions).
pub fn feature_expression_sites(features: &[FeatureNode]) -> Vec<FeatureExprSite> {
    let mut out = Vec::new();
    let mut push = |id: FeatureId, name: &str, field: String, expr: &Option<String>| {
        if let Some(e) = expr.as_ref().filter(|e| !e.trim().is_empty()) {
            out.push(FeatureExprSite { feature_id: id, feature_name: name.to_string(), field, expr: e.clone() });
        }
    };
    for f in features {
        match f {
            FeatureNode::Extrude(e) => {
                push(e.id, &e.name, "depth".into(), &e.depth_expr);
                push(e.id, &e.name, "offset".into(), &e.offset_expr);
            }
            FeatureNode::Plane(p) => push(p.id, &p.name, "offset".into(), &p.offset_expr),
            FeatureNode::Sketch(s) => {
                for c in &s.constraints {
                    if let inventia_math::SketchConstraint::Dimension { id, expression, .. } = c {
                        push(s.id, &s.name, format!("dimension D{id}"), expression);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Human-readable list of places using `#name` (features first, then other variables).
pub fn usage_of(name: &str, sites: &[FeatureExprSite], vars: &[StudioVariable]) -> Vec<String> {
    let mut out: Vec<String> = sites
        .iter()
        .filter(|s| references(&s.expr, name))
        .map(|s| format!("{} ({})", s.feature_name, s.field))
        .collect();
    out.extend(
        vars.iter()
            .filter(|v| !names_equal(&v.name, name) && references(&v.expression, name))
            .map(|v| format!("variable #{}", v.name)),
    );
    out
}

// ---------------------------------------------------------------------------------------------
// Evaluation with diagnostics
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum VarError {
    InvalidName(String),
    DuplicateName,
    Parse(String),
    UnknownVariable(String),
    /// Names forming the cycle, starting and ending with the same variable.
    Cycle(Vec<String>),
    DependsOnInvalid(String),
}

impl VarError {
    pub fn message(&self) -> String {
        match self {
            VarError::InvalidName(m) => format!("Invalid name: {m}"),
            VarError::DuplicateName => "Another variable has the same name".into(),
            VarError::Parse(m) => m.clone(),
            VarError::UnknownVariable(n) => format!("Unknown variable #{n}"),
            VarError::Cycle(path) => {
                format!("Circular reference: {}", path.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(" -> "))
            }
            VarError::DependsOnInvalid(n) => format!("Uses #{n}, which has an error"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VarEval {
    pub value: Option<f64>,
    pub error: Option<VarError>,
}

/// Evaluates a variable table in dependency order (row order is irrelevant) and reports, per
/// row, either the value or why it cannot be evaluated.
pub fn evaluate_table(vars: &[StudioVariable]) -> Vec<VarEval> {
    let n = vars.len();
    let mut errors: Vec<Option<VarError>> = vec![None; n];
    let idx_of = |name: &str| vars.iter().position(|v| names_equal(&v.name, name));

    for (i, v) in vars.iter().enumerate() {
        if let Err(m) = validate_identifier(&v.name) {
            errors[i] = Some(VarError::InvalidName(m));
        } else if vars.iter().enumerate().any(|(j, w)| j != i && names_equal(&w.name, &v.name)) {
            errors[i] = Some(VarError::DuplicateName);
        }
    }

    // Dependency edges (only #refs; bare-name references are resolved by the evaluator).
    let deps: Vec<Vec<usize>> = vars
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mut d = Vec::new();
            for r in find_references(&v.expression) {
                match idx_of(&r) {
                    Some(j) => d.push(j),
                    None => {
                        if errors[i].is_none() {
                            errors[i] = Some(VarError::UnknownVariable(r));
                        }
                    }
                }
            }
            d
        })
        .collect();

    // Cycles: DFS with an explicit stack path.
    let mut state = vec![0u8; n]; // 0 = new, 1 = on stack, 2 = done
    fn dfs(u: usize, deps: &[Vec<usize>], state: &mut [u8], path: &mut Vec<usize>, cycles: &mut Vec<Vec<usize>>) {
        state[u] = 1;
        path.push(u);
        for &w in &deps[u] {
            if state[w] == 1 {
                let start = path.iter().position(|&p| p == w).unwrap_or(0);
                let mut c = path[start..].to_vec();
                c.push(w);
                cycles.push(c);
            } else if state[w] == 0 {
                dfs(w, deps, state, path, cycles);
            }
        }
        path.pop();
        state[u] = 2;
    }
    let mut cycles = Vec::new();
    for i in 0..n {
        if state[i] == 0 {
            dfs(i, &deps, &mut state, &mut Vec::new(), &mut cycles);
        }
    }
    for c in &cycles {
        let names: Vec<String> = c.iter().map(|&k| vars[k].name.clone()).collect();
        for &k in &c[..c.len() - 1] {
            if errors[k].is_none() {
                // Rotate so the message starts at this variable.
                let pos = c[..c.len() - 1].iter().position(|&p| p == k).unwrap_or(0);
                let mut rot: Vec<String> = names[pos..names.len() - 1].to_vec();
                rot.extend_from_slice(&names[..pos]);
                rot.push(vars[k].name.clone());
                errors[k] = Some(VarError::Cycle(rot));
            }
        }
    }

    // Topological evaluation.
    let mut values: Vec<Option<f64>> = vec![None; n];
    let mut done = vec![false; n];
    let mut progress = true;
    while progress {
        progress = false;
        for i in 0..n {
            if done[i] {
                continue;
            }
            if errors[i].is_some() {
                done[i] = true;
                progress = true;
                continue;
            }
            if !deps[i].iter().all(|&j| done[j]) {
                continue;
            }
            if let Some(&bad) = deps[i].iter().find(|&&j| values[j].is_none()) {
                errors[i] = Some(VarError::DependsOnInvalid(vars[bad].name.clone()));
                done[i] = true;
                progress = true;
                continue;
            }
            let table: Vec<(String, f64)> =
                (0..n).filter(|&j| values[j].is_some()).map(|j| (vars[j].name.clone(), values[j].unwrap_or(0.0))).collect();
            match inventia_math::eval_cad_expression(&vars[i].expression, &table, vars[i].is_angle) {
                Ok(v) if v.is_finite() => values[i] = Some(v),
                Ok(_) => errors[i] = Some(VarError::Parse("Result is not a finite number".into())),
                Err(m) => {
                    errors[i] = Some(match unknown_name_in(&m) {
                        Some(name) => VarError::UnknownVariable(name),
                        None => VarError::Parse(m),
                    })
                }
            }
            done[i] = true;
            progress = true;
        }
    }
    (0..n).map(|i| VarEval { value: values[i], error: errors[i].clone() }).collect()
}

fn unknown_name_in(msg: &str) -> Option<String> {
    let rest = msg.strip_prefix("Unknown variable or function '")?;
    let name = rest.split('\'').next()?;
    Some(name.trim_start_matches('#').to_string())
}

/// Evaluates a free expression (feature field / override) against an evaluated table.
pub fn eval_with_table(expr: &str, vars: &[StudioVariable], is_angle: bool) -> Result<f64, String> {
    if expr.trim().is_empty() {
        return Err("Enter a value".into());
    }
    for r in find_references(expr) {
        if !vars.iter().any(|v| names_equal(&v.name, &r)) {
            return Err(format!("Unknown variable #{r}"));
        }
    }
    let table: Vec<(String, f64)> = vars.iter().map(|v| (v.name.clone(), v.value_mm)).collect();
    match inventia_math::eval_cad_expression(expr, &table, is_angle) {
        Ok(v) if v.is_finite() => Ok(v),
        Ok(_) => Err("Result is not a finite number".into()),
        Err(m) => Err(match unknown_name_in(&m) {
            Some(n) => format!("Unknown variable #{n}"),
            None => m,
        }),
    }
}

/// "12.5 mm", "30 deg", "true".
pub fn format_value(v: f64, kind: &VarKind) -> String {
    match kind {
        VarKind::Boolean => if v > 0.5 { "true".into() } else { "false".into() },
        VarKind::Angle => format!("{} deg", format_number(v)),
        _ => format!("{} mm", format_number(v)),
    }
}

pub fn format_number(v: f64) -> String {
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.to_string() }
}

// ---------------------------------------------------------------------------------------------
// Configuration overrides
// ---------------------------------------------------------------------------------------------

/// One configurable source variable with the instance's current override.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigRow {
    pub name: String,
    pub kind: VarKind,
    pub default_value: f64,
    pub default_expr: String,
    pub override_value: Option<f64>,
    /// Expression text being edited (shown in the field).
    pub text: String,
}

impl ConfigRow {
    pub fn effective(&self) -> f64 {
        self.override_value.unwrap_or(self.default_value)
    }
    pub fn is_overridden(&self) -> bool {
        self.override_value.is_some_and(|v| (v - self.default_value).abs() > 1e-9)
    }
}

/// Rows for the source's configurable variables; overrides are matched like the server
/// (case-insensitive, `#` optional). Overrides without a source variable are returned as
/// `orphans` so they are not silently dropped.
pub fn build_config_rows(source: &[StudioVariable], overrides: &[(String, f64)]) -> (Vec<ConfigRow>, Vec<(String, f64)>) {
    let rows: Vec<ConfigRow> = source
        .iter()
        .filter(|v| v.configurable)
        .map(|v| {
            let ov = overrides.iter().find(|(n, _)| names_equal(n, &v.name)).map(|(_, x)| *x);
            let kind = var_kind(v);
            let eff = ov.unwrap_or(v.value_mm);
            ConfigRow {
                name: v.name.clone(),
                text: format_number(eff),
                kind,
                default_value: v.value_mm,
                default_expr: base_expression(&v.expression).to_string(),
                override_value: ov,
            }
        })
        .collect();
    let orphans = overrides
        .iter()
        .filter(|(n, _)| !source.iter().any(|v| v.configurable && names_equal(&v.name, n)))
        .cloned()
        .collect();
    (rows, orphans)
}

/// Overrides to store: only values that differ from the source default, plus untouched
/// orphans. A row reset to its default disappears from the list (follows the source again).
pub fn rows_to_overrides(rows: &[ConfigRow], orphans: &[(String, f64)]) -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> =
        rows.iter().filter(|r| r.is_overridden()).map(|r| (r.name.clone(), r.effective())).collect();
    out.extend(orphans.iter().cloned());
    out
}

/// Sets (`Some`) or resets (`None`) one override in a raw override list.
pub fn merge_override(overrides: &[(String, f64)], name: &str, value: Option<f64>) -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> = overrides.iter().filter(|(n, _)| !names_equal(n, name)).cloned().collect();
    if let Some(v) = value {
        let pos = overrides.iter().position(|(n, _)| names_equal(n, name)).unwrap_or(out.len()).min(out.len());
        out.insert(pos, (clean_name(name), v));
    }
    out
}

/// Same-semantics filter for the insert dialogs' `(name, value, text)` triplets.
pub fn effective_overrides(edits: &[(String, f64, String)], source: &[StudioVariable]) -> Vec<(String, f64)> {
    edits
        .iter()
        .filter(|(n, v, _)| match source.iter().find(|s| names_equal(&s.name, n)) {
            Some(s) => (s.value_mm - v).abs() > 1e-9,
            None => true,
        })
        .map(|(n, v, _)| (n.clone(), *v))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_protocol::var_refs::rename_references;

    fn var(name: &str, expr: &str) -> StudioVariable {
        StudioVariable { name: name.into(), expression: expr.into(), value_mm: 0.0, is_angle: false, configurable: false }
    }

    #[test]
    fn identifier_validation() {
        assert!(validate_identifier("width").is_ok());
        assert!(validate_identifier("#_w2").is_ok());
        assert!(validate_identifier("").is_err());
        assert!(validate_identifier("#").is_err());
        assert!(validate_identifier("2w").is_err());
        assert!(validate_identifier("w-1").is_err());
        assert!(validate_identifier("a b").is_err());
        assert!(validate_identifier("mm").is_err());
        assert!(validate_identifier("PI").is_err());
        assert!(validate_identifier("sqrt").is_err());
        assert!(validate_identifier(&"x".repeat(MAX_NAME_LEN + 1)).is_err());
    }

    #[test]
    fn reference_search_word_boundaries() {
        assert_eq!(find_references("#len*2 + #length - #LEN"), vec!["len".to_string(), "length".to_string()]);
        assert!(references("#length + 1", "length"));
        assert!(!references("#length + 1", "len"));
        assert!(references("(#len)", "len"));
        assert!(!references("#len_x", "len"));
        assert!(!references("10mm /*opts:A=#len*/", "len"));
        assert!(references("#Len", "len"));
    }

    #[test]
    fn rename_rewrites_whole_tokens_only() {
        assert_eq!(rename_references("#len + #length*#len_2 - (#LEN)", "len", "size"), "#size + #length*#len_2 - (#size)");
        assert_eq!(rename_references("#length", "len", "size"), "#length");
        assert_eq!(rename_references("#len", "len", "#size"), "#size");
        assert_eq!(rename_references("5 /*bool*/", "len", "x"), "5 /*bool*/");
    }

    #[test]
    fn rename_in_variables_and_features() {
        let vars = vec![var("len", "10"), var("double", "#len*2"), var("other", "#length")];
        let out = rename_in_variables(&vars, 0, "size");
        assert_eq!(out[0].name, "size");
        assert_eq!(out[1].expression, "#size*2");
        assert_eq!(out[2].expression, "#length");

        let plane = FeatureNode::Plane(inventia_protocol::PlaneData {
            id: 7,
            name: "Plane 1".into(),
            base: inventia_protocol::SketchPlaneRef::Datum(inventia_math::DatumPlane::Top),
            offset_mm: 10.0,
            tilt_u_deg: 0.0,
            tilt_v_deg: 0.0,
            frame: inventia_protocol::SketchPlaneRef::Datum(inventia_math::DatumPlane::Top).frame(),
            visible: true,
            mode: Default::default(),
            offset_expr: Some("#len + 1".into()),
            display_size_mm: None,
        });
        let sites = feature_expression_sites(std::slice::from_ref(&plane));
        assert_eq!(sites.len(), 1);
        assert_eq!(usage_of("len", &sites, &vars), vec!["Plane 1 (offset)".to_string(), "variable #double".to_string()]);
        let changed = rename_in_features(&[plane], "len", "size");
        assert_eq!(changed.len(), 1);
        let FeatureNode::Plane(p) = &changed[0] else { panic!() };
        assert_eq!(p.offset_expr.as_deref(), Some("#size + 1"));
    }

    #[test]
    fn evaluation_in_dependency_order() {
        let vars = vec![var("b", "#a * 2"), var("a", "5mm + 1cm")];
        let r = evaluate_table(&vars);
        assert_eq!(r[1].value, Some(15.0));
        assert_eq!(r[0].value, Some(30.0));
    }

    #[test]
    fn cycle_and_unknown_reporting() {
        let vars = vec![var("a", "#b + 1"), var("b", "#c + 1"), var("c", "#a"), var("d", "#a + 1"), var("e", "#nope")];
        let r = evaluate_table(&vars);
        assert_eq!(r[0].error, Some(VarError::Cycle(vec!["a".into(), "b".into(), "c".into(), "a".into()])));
        assert_eq!(r[1].error, Some(VarError::Cycle(vec!["b".into(), "c".into(), "a".into(), "b".into()])));
        assert!(matches!(r[2].error, Some(VarError::Cycle(_))));
        assert_eq!(r[3].error, Some(VarError::DependsOnInvalid("a".into())));
        assert_eq!(r[4].error, Some(VarError::UnknownVariable("nope".into())));
        assert!(r[0].error.as_ref().unwrap().message().contains("#a -> #b -> #c -> #a"));

        let selfref = evaluate_table(&[var("x", "#x + 1")]);
        assert_eq!(selfref[0].error, Some(VarError::Cycle(vec!["x".into(), "x".into()])));
    }

    #[test]
    fn duplicate_invalid_and_parse_errors() {
        let r = evaluate_table(&[var("w", "1"), var("W", "2"), var("9x", "1"), var("p", "3 +* 4")]);
        assert_eq!(r[0].error, Some(VarError::DuplicateName));
        assert_eq!(r[1].error, Some(VarError::DuplicateName));
        assert!(matches!(r[2].error, Some(VarError::InvalidName(_))));
        assert!(matches!(r[3].error, Some(VarError::Parse(_))));
        // Bare unknown identifiers are classified as unknown variables too.
        let r = evaluate_table(&[var("q", "foo + 1")]);
        assert_eq!(r[0].error, Some(VarError::UnknownVariable("foo".into())));
    }

    #[test]
    fn kinds_and_metadata() {
        let mut v = var("c", "20mm /*opts:Small=10mm,Large=20mm*/");
        assert_eq!(var_kind(&v), VarKind::Choice(vec![("Small".into(), "10mm".into()), ("Large".into(), "20mm".into())]));
        assert_eq!(base_expression(&v.expression), "20mm");
        assert_eq!(with_base(&v.expression, "10mm"), "10mm /*opts:Small=10mm,Large=20mm*/");
        v.value_mm = 1.0;
        let b = convert_kind(&v, &VarKind::Boolean);
        assert_eq!(b.expression, "1 /*bool*/");
        let l = convert_kind(&b, &VarKind::Angle);
        assert!(l.is_angle);
        assert_eq!(l.expression, "1");
        assert_eq!(format_value(12.5, &VarKind::Length), "12.5 mm");
        assert_eq!(format_value(30.0, &VarKind::Angle), "30 deg");
        assert_eq!(format_number(-0.00001), "0");
    }

    #[test]
    fn override_merge_and_reset() {
        let mut w = var("width", "40mm");
        w.value_mm = 40.0;
        w.configurable = true;
        let mut h = var("height", "10mm");
        h.value_mm = 10.0;
        h.configurable = true;
        let hidden = var("internal", "1");
        let source = vec![w, h, hidden];

        let (mut rows, orphans) = build_config_rows(&source, &[("#WIDTH".into(), 55.0), ("gone".into(), 3.0)]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].override_value, Some(55.0));
        assert_eq!(rows[0].text, "55");
        assert_eq!(rows[1].override_value, None);
        assert_eq!(rows[1].effective(), 10.0);
        assert_eq!(orphans, vec![("gone".to_string(), 3.0)]);

        rows[1].override_value = Some(12.0);
        assert_eq!(rows_to_overrides(&rows, &orphans), vec![("width".into(), 55.0), ("height".into(), 12.0), ("gone".into(), 3.0)]);
        // Reset to default removes the override; equal-to-default values are not stored.
        rows[0].override_value = None;
        rows[1].override_value = Some(10.0);
        assert_eq!(rows_to_overrides(&rows, &[]), Vec::<(String, f64)>::new());

        let raw = vec![("a".to_string(), 1.0), ("b".to_string(), 2.0)];
        assert_eq!(merge_override(&raw, "#B", Some(5.0)), vec![("a".to_string(), 1.0), ("B".to_string(), 5.0)]);
        assert_eq!(merge_override(&raw, "a", None), vec![("b".to_string(), 2.0)]);
        assert_eq!(merge_override(&raw, "c", Some(3.0)).len(), 3);

        let edits = vec![("width".to_string(), 40.0, "40".to_string()), ("height".to_string(), 11.0, "11".to_string())];
        assert_eq!(effective_overrides(&edits, &source), vec![("height".to_string(), 11.0)]);
    }
}
