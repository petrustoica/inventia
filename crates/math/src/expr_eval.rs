#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

/// A CAD studio variable definition with parametric expression and evaluated cache.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioVariable {
    pub name: String,
    pub expression: String,
    pub value_mm: f64,
    pub is_angle: bool,
    pub configurable: bool,
}

/// Evaluates a table of CAD variables in order, allowing subsequent variables to reference earlier ones.
pub fn evaluate_variable_table(vars: &mut [StudioVariable]) {
    let mut resolved: Vec<(String, f64)> = Vec::with_capacity(vars.len());
    for v in vars.iter_mut() {
        if let Ok(val) = eval_cad_expression(&v.expression, &resolved, v.is_angle) {
            v.value_mm = val;
        }
        resolved.push((v.name.clone(), v.value_mm));
    }
}

/// Evaluates a table in dependency order, whatever the row order. Unlike a plain re-evaluation
/// it refuses a table that has no answer: a formula that needs itself, directly or through others.
pub fn evaluate_variables_strict(vars: &mut [StudioVariable]) -> Result<(), String> {
    let mut known: Vec<(String, f64)> = Vec::with_capacity(vars.len());
    let mut open: Vec<usize> = (0..vars.len()).collect();
    while !open.is_empty() {
        let mut waiting = Vec::new();
        for &i in &open {
            match eval_cad_expression(&vars[i].expression, &known, vars[i].is_angle) {
                Ok(v) if v.is_finite() => {
                    vars[i].value_mm = v;
                    known.push((vars[i].name.clone(), v));
                }
                _ => waiting.push(i),
            }
        }
        if waiting.len() == open.len() {
            // Nothing more can be worked out: a wrong formula, or a circle.
            let all: Vec<(String, f64)> = vars.iter().map(|v| (v.name.clone(), if v.value_mm == 0.0 { 1.0 } else { v.value_mm })).collect();
            for &i in &waiting {
                eval_cad_expression(&vars[i].expression, &all, vars[i].is_angle).map_err(|e| format!("#{} = {:?}: {e}", vars[i].name, vars[i].expression))?;
            }
            let names: Vec<String> = waiting.iter().map(|&i| format!("#{}", vars[i].name)).collect();
            return Err(format!("these variables have no value, because their formulas depend on each other in a circle: {}", names.join(", ")));
        }
        open = waiting;
    }
    Ok(())
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Unit {
    Mm,
    Cm,
    M,
    Inch,
    Ft,
    Mil,
    Deg,
    Rad,
}

impl Unit {
    pub fn to_canonical(self) -> f64 {
        match self {
            Self::Mm => 1.0,
            Self::Cm => 10.0,
            Self::M => 1000.0,
            Self::Inch => 25.4,
            Self::Ft => 304.8,
            Self::Mil => 0.0254,
            Self::Deg => 1.0,
            Self::Rad => 180.0 / PI,
        }
    }

    pub fn is_angle(self) -> bool {
        matches!(self, Self::Deg | Self::Rad)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TermValue {
    val: f64,
    unit: Option<Unit>,
}

impl TermValue {
    fn new(val: f64, unit: Option<Unit>) -> Self {
        Self { val, unit }
    }

    fn to_canonical(self, default_is_angle: bool) -> f64 {
        let factor = self.unit.map(|u| u.to_canonical()).unwrap_or_else(|| {
            if default_is_angle {
                Unit::Deg.to_canonical()
            } else {
                Unit::Mm.to_canonical()
            }
        });
        self.val * factor
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(f64, Option<Unit>),
    Ident(String),
    UnitSuffix(Unit),
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    LParen,
    RParen,
    Comma,
}

fn tokenize(expr: &str) -> Result<Vec<Token>, String> {
    let expr = expr.trim().trim_start_matches('=').trim();
    let mut chars = expr.char_indices().peekable();
    let mut tokens = Vec::new();

    while let Some(&(i, ch)) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }

        if ch == '+' {
            tokens.push(Token::Plus);
            chars.next();
            continue;
        }
        if ch == '-' {
            tokens.push(Token::Minus);
            chars.next();
            continue;
        }
        if ch == '*' {
            tokens.push(Token::Star);
            chars.next();
            continue;
        }
        if ch == '/' {
            tokens.push(Token::Slash);
            chars.next();
            continue;
        }
        if ch == '^' {
            tokens.push(Token::Caret);
            chars.next();
            continue;
        }
        if ch == '(' {
            tokens.push(Token::LParen);
            chars.next();
            continue;
        }
        if ch == ')' {
            tokens.push(Token::RParen);
            chars.next();
            continue;
        }
        if ch == ',' {
            tokens.push(Token::Comma);
            chars.next();
            continue;
        }

        // Degree symbol: '°'
        if ch == '°' {
            tokens.push(Token::UnitSuffix(Unit::Deg));
            chars.next();
            continue;
        }

        // Variable reference starting with '#'
        if ch == '#' {
            chars.next();
            let start = chars.peek().map(|&(pos, _)| pos).unwrap_or(expr.len());
            while let Some(&(_, c)) = chars.peek() {
                if c.is_alphanumeric() || c == '_' {
                    chars.next();
                } else {
                    break;
                }
            }
            let end = chars.peek().map(|&(pos, _)| pos).unwrap_or(expr.len());
            let name = &expr[start..end];
            if name.is_empty() {
                return Err("Empty variable name after '#' in expression".to_string());
            }
            tokens.push(Token::Ident(format!("#{name}")));
            continue;
        }

        // Number: digits, decimal point, optional unit suffix
        if ch.is_ascii_digit() || (ch == '.' && chars.clone().nth(1).is_some_and(|(_, c2)| c2.is_ascii_digit())) {
            let start = i;
            let mut has_dot = false;
            while let Some(&(_, c)) = chars.peek() {
                if c.is_ascii_digit() {
                    chars.next();
                } else if c == '.' && !has_dot {
                    has_dot = true;
                    chars.next();
                } else {
                    break;
                }
            }
            let end_num = chars.peek().map(|&(pos, _)| pos).unwrap_or(expr.len());
            let num_str = &expr[start..end_num];
            let val: f64 = num_str.parse().map_err(|e| format!("Invalid number '{num_str}': {e}"))?;

            // Check if immediately followed by unit suffix (e.g. 5mm, 10in, 90deg, 180°)
            let unit = check_peek_unit(&mut chars, expr);
            tokens.push(Token::Number(val, unit));
            continue;
        }

        // Identifier or unit suffix
        if ch.is_alphabetic() || ch == '_' {
            let start = i;
            while let Some(&(_, c)) = chars.peek() {
                if c.is_alphanumeric() || c == '_' {
                    chars.next();
                } else {
                    break;
                }
            }
            let end = chars.peek().map(|&(pos, _)| pos).unwrap_or(expr.len());
            let word = &expr[start..end];
            if let Some(unit) = parse_unit_name(word) {
                // If previous token was a number without a unit, or a closing paren, we can attach or emit unit
                tokens.push(Token::UnitSuffix(unit));
            } else {
                tokens.push(Token::Ident(word.to_string()));
            }
            continue;
        }

        return Err(format!("Unexpected character in expression: '{ch}'"));
    }

    Ok(tokens)
}

fn parse_unit_name(word: &str) -> Option<Unit> {
    match word.to_ascii_lowercase().as_str() {
        "mm" => Some(Unit::Mm),
        "cm" => Some(Unit::Cm),
        "m" => Some(Unit::M),
        "in" | "inch" | "inches" => Some(Unit::Inch),
        "ft" | "feet" => Some(Unit::Ft),
        "mil" | "mils" => Some(Unit::Mil),
        "deg" | "degree" | "degrees" => Some(Unit::Deg),
        "rad" | "radian" | "radians" => Some(Unit::Rad),
        _ => None,
    }
}

fn check_peek_unit(
    chars: &mut std::iter::Peekable<std::str::CharIndices>,
    expr: &str,
) -> Option<Unit> {
    if let Some(&(_, ch)) = chars.peek() {
        if ch == '°' {
            chars.next();
            return Some(Unit::Deg);
        }
        if ch.is_alphabetic() {
            let mut clone = chars.clone();
            let start = clone.next().unwrap().0;
            while let Some(&(_, c)) = clone.peek() {
                if c.is_alphabetic() {
                    clone.next();
                } else {
                    break;
                }
            }
            let end = clone.peek().map(|&(pos, _)| pos).unwrap_or(expr.len());
            let word = &expr[start..end];
            if let Some(unit) = parse_unit_name(word) {
                *chars = clone;
                return Some(unit);
            }
        }
    }
    None
}

struct Parser<'a> {
    tokens: Vec<Token>,
    pos: usize,
    vars: &'a [(String, f64)],
    default_is_angle: bool,
}

impl<'a> Parser<'a> {
    fn new(tokens: Vec<Token>, vars: &'a [(String, f64)], default_is_angle: bool) -> Self {
        Self {
            tokens,
            pos: 0,
            vars,
            default_is_angle,
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        if self.pos < self.tokens.len() {
            let tok = self.tokens[self.pos].clone();
            self.pos += 1;
            Some(tok)
        } else {
            None
        }
    }

    fn parse_expression(&mut self) -> Result<TermValue, String> {
        // Parse additive terms: list of (sign: f64, TermValue)
        let mut terms: Vec<(f64, TermValue)> = Vec::new();

        // Check for leading unary + or -
        let first_sign = if let Some(Token::Plus) = self.peek() {
            self.next();
            1.0
        } else if let Some(Token::Minus) = self.peek() {
            self.next();
            -1.0
        } else {
            1.0
        };

        let first_term = self.parse_multiplicative_term()?;
        terms.push((first_sign, first_term));

        while let Some(tok) = self.peek() {
            match tok {
                Token::Plus => {
                    self.next();
                    let term = self.parse_multiplicative_term()?;
                    terms.push((1.0, term));
                }
                Token::Minus => {
                    self.next();
                    let term = self.parse_multiplicative_term()?;
                    terms.push((-1.0, term));
                }
                _ => break,
            }
        }

        // Smart unit inference:
        // For each term with no unit, look ahead to find the next explicitly-united term.
        // If not found ahead, look backwards to the most recent united term.
        // If none found anywhere, default to canonical (mm or deg).
        let n = terms.len();
        let mut final_unit = None;

        let mut term_units: Vec<Option<Unit>> = terms.iter().map(|(_, t)| t.unit).collect();
        for i in 0..n {
            if term_units[i].is_none() {
                // Look forward
                let forward_unit = term_units[(i + 1)..n].iter().flatten().copied().next();
                if let Some(u) = forward_unit {
                    term_units[i] = Some(u);
                } else {
                    // Look backward
                    let backward_unit = term_units[..i].iter().rev().flatten().copied().next();
                    if let Some(u) = backward_unit {
                        term_units[i] = Some(u);
                    }
                }
            }
            if final_unit.is_none() && term_units[i].is_some() {
                final_unit = term_units[i];
            }
        }

        let mut sum_canonical = 0.0;
        for (i, &(sign, term)) in terms.iter().enumerate() {
            let u = term_units[i];
            let factor = u.map(|unit| unit.to_canonical()).unwrap_or_else(|| {
                if self.default_is_angle {
                    Unit::Deg.to_canonical()
                } else {
                    Unit::Mm.to_canonical()
                }
            });
            sum_canonical += sign * term.val * factor;
        }

        // If a dominant unit exists, convert canonical sum back to term.val in that unit
        let (out_val, out_unit) = if let Some(u) = final_unit {
            (sum_canonical / u.to_canonical(), Some(u))
        } else {
            (sum_canonical, None)
        };

        Ok(TermValue::new(out_val, out_unit))
    }

    fn parse_multiplicative_term(&mut self) -> Result<TermValue, String> {
        let mut left = self.parse_power()?;

        while let Some(tok) = self.peek() {
            match tok {
                Token::Star => {
                    self.next();
                    let right = self.parse_power()?;
                    left = self.mul_terms(left, right);
                }
                Token::Slash => {
                    self.next();
                    let right = self.parse_power()?;
                    left = self.div_terms(left, right)?;
                }
                _ => break,
            }
        }

        Ok(left)
    }

    fn mul_terms(&self, a: TermValue, b: TermValue) -> TermValue {
        match (a.unit, b.unit) {
            (Some(ua), None) => TermValue::new(a.val * b.val, Some(ua)),
            (None, Some(ub)) => TermValue::new(a.val * b.val, Some(ub)),
            (Some(ua), Some(ub)) => {
                // Dimensional product: canonical mm * canonical mm
                let val_canon = (a.val * ua.to_canonical()) * (b.val * ub.to_canonical());
                TermValue::new(val_canon, None)
            }
            (None, None) => TermValue::new(a.val * b.val, None),
        }
    }

    fn div_terms(&self, a: TermValue, b: TermValue) -> Result<TermValue, String> {
        if b.val.abs() < 1e-15 {
            return Err("Division by zero in expression".to_string());
        }
        match (a.unit, b.unit) {
            (Some(ua), None) => Ok(TermValue::new(a.val / b.val, Some(ua))),
            // User CAD shorthand: "5/2in" -> (5.0 / 2.0) with unit "in"
            (None, Some(ub)) => Ok(TermValue::new(a.val / b.val, Some(ub))),
            (Some(ua), Some(ub)) => {
                // Dimensionless ratio
                let val = (a.val * ua.to_canonical()) / (b.val * ub.to_canonical());
                Ok(TermValue::new(val, None))
            }
            (None, None) => Ok(TermValue::new(a.val / b.val, None)),
        }
    }

    fn parse_power(&mut self) -> Result<TermValue, String> {
        let base = self.parse_atom()?;
        if let Some(Token::Caret) = self.peek() {
            self.next();
            let exp = self.parse_power()?;
            Ok(TermValue::new(base.val.powf(exp.val), base.unit))
        } else {
            Ok(base)
        }
    }

    fn parse_atom(&mut self) -> Result<TermValue, String> {
        match self.next() {
            Some(Token::Number(val, mut unit)) => {
                // If followed by standalone UnitSuffix (e.g. "5 mm"), absorb it
                if unit.is_none()
                    && let Some(Token::UnitSuffix(u)) = self.peek()
                {
                    unit = Some(*u);
                    self.next();
                }
                Ok(TermValue::new(val, unit))
            }
            Some(Token::Ident(name)) => {
                let name_lower = name.to_ascii_lowercase();

                // Check for built-in constants
                if name_lower == "pi" {
                    return Ok(TermValue::new(PI, None));
                }

                // Check for function calls: sin, cos, tan, sqrt, abs, min, max
                if let Some(Token::LParen) = self.peek() {
                    self.next(); // consume '('
                    let res = self.evaluate_function(&name_lower)?;
                    return Ok(res);
                }

                // Variable lookup
                let lookup = name.trim_start_matches('#');
                for (var_name, var_val) in self.vars {
                    if var_name.trim_start_matches('#').eq_ignore_ascii_case(lookup) {
                        // Inherit unit suffix if following variable (e.g. "#v1 mm")
                        let mut unit = None;
                        if let Some(Token::UnitSuffix(u)) = self.peek() {
                            unit = Some(*u);
                            self.next();
                        }
                        return Ok(TermValue::new(*var_val, unit));
                    }
                }

                Err(format!("Unknown variable or function '{name}' in expression"))
            }
            Some(Token::LParen) => {
                let mut inner = self.parse_expression()?;
                if let Some(Token::RParen) = self.next() {
                    // Check if parenthesized group is immediately followed by a unit suffix, e.g. "(5 + 2)in"
                    if let Some(Token::UnitSuffix(u)) = self.peek() {
                        let attached_unit = *u;
                        self.next();
                        inner.unit = Some(attached_unit);
                    }
                    Ok(inner)
                } else {
                    Err("Unmatched opening parenthesis in expression".to_string())
                }
            }
            Some(Token::Minus) => {
                let atom = self.parse_atom()?;
                Ok(TermValue::new(-atom.val, atom.unit))
            }
            Some(Token::Plus) => self.parse_atom(),
            other => Err(format!("Unexpected token in expression: {:?}", other)),
        }
    }

    fn evaluate_function(&mut self, fn_name: &str) -> Result<TermValue, String> {
        match fn_name {
            "sin" | "cos" | "tan" => {
                let arg = self.parse_expression()?;
                self.expect_rparen()?;
                // CAD standard: angles are interpreted in degrees unless explicitly tagged as Rad
                let rad = if arg.unit == Some(Unit::Rad) {
                    arg.val
                } else {
                    arg.val.to_radians()
                };
                let val = match fn_name {
                    "sin" => rad.sin(),
                    "cos" => rad.cos(),
                    "tan" => rad.tan(),
                    _ => unreachable!(),
                };
                Ok(TermValue::new(val, None))
            }
            "sqrt" => {
                let arg = self.parse_expression()?;
                self.expect_rparen()?;
                if arg.val < 0.0 {
                    return Err("Cannot take square root of negative number".to_string());
                }
                Ok(TermValue::new(arg.val.sqrt(), arg.unit))
            }
            "abs" => {
                let arg = self.parse_expression()?;
                self.expect_rparen()?;
                Ok(TermValue::new(arg.val.abs(), arg.unit))
            }
            "min" => {
                let a = self.parse_expression()?;
                self.expect_comma()?;
                let b = self.parse_expression()?;
                self.expect_rparen()?;
                let a_canon = a.to_canonical(self.default_is_angle);
                let b_canon = b.to_canonical(self.default_is_angle);
                if a_canon <= b_canon {
                    Ok(TermValue::new(a_canon, None))
                } else {
                    Ok(TermValue::new(b_canon, None))
                }
            }
            "max" => {
                let a = self.parse_expression()?;
                self.expect_comma()?;
                let b = self.parse_expression()?;
                self.expect_rparen()?;
                let a_canon = a.to_canonical(self.default_is_angle);
                let b_canon = b.to_canonical(self.default_is_angle);
                if a_canon >= b_canon {
                    Ok(TermValue::new(a_canon, None))
                } else {
                    Ok(TermValue::new(b_canon, None))
                }
            }
            _ => Err(format!("Unknown CAD function '{fn_name}'")),
        }
    }

    fn expect_comma(&mut self) -> Result<(), String> {
        if let Some(Token::Comma) = self.next() {
            Ok(())
        } else {
            Err("Expected comma separating function arguments".to_string())
        }
    }

    fn expect_rparen(&mut self) -> Result<(), String> {
        if let Some(Token::RParen) = self.next() {
            Ok(())
        } else {
            Err("Expected closing parenthesis ')'".to_string())
        }
    }
}

fn strip_block_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next(); // consume '*'
            let mut depth = 1;
            while let Some(c2) = chars.next() {
                if c2 == '/' && chars.peek() == Some(&'*') {
                    chars.next();
                    depth += 1;
                } else if c2 == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Evaluates a CAD expression string with variable substitution and smart unit inference.
///
/// Returns the result in canonical units (`mm` for linear dimensions, `deg` for angular dimensions).
pub fn eval_cad_expression(
    expr: &str,
    vars: &[(String, f64)],
    default_is_angle: bool,
) -> Result<f64, String> {
    let stripped = strip_block_comments(expr);
    let trimmed = stripped.trim().trim_start_matches('=').trim();
    if trimmed.is_empty() {
        return Ok(0.0);
    }
    if trimmed.eq_ignore_ascii_case("true") {
        return Ok(1.0);
    }
    if trimmed.eq_ignore_ascii_case("false") {
        return Ok(0.0);
    }

    let tokens = tokenize(trimmed)?;
    if tokens.is_empty() {
        return Ok(0.0);
    }

    let mut parser = Parser::new(tokens, vars, default_is_angle);
    let term = parser.parse_expression()?;

    if parser.pos < parser.tokens.len() {
        return Err(format!(
            "Unexpected trailing input at end of expression: {:?}",
            &parser.tokens[parser.pos..]
        ));
    }

    Ok(term.to_canonical(default_is_angle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_strict_table_takes_any_order_and_refuses_circles() {
        let var = |name: &str, e: &str| StudioVariable { name: name.into(), expression: e.into(), value_mm: 5.0, is_angle: false, configurable: false };
        let mut t = vec![var("a", "#b * 2"), var("b", "#c + 1"), var("c", "3")];
        evaluate_variables_strict(&mut t).unwrap();
        assert_eq!(t.iter().map(|v| v.value_mm).collect::<Vec<_>>(), [8.0, 4.0, 3.0]);
        let e = evaluate_variables_strict(&mut [var("w", "#w + 1"), var("d", "2")]).unwrap_err();
        assert!(e.contains("#w") && !e.contains("#d"), "{e}");
        let e = evaluate_variables_strict(&mut [var("a", "#b"), var("b", "#a")]).unwrap_err();
        assert!(e.contains("circle"), "{e}");
        let e = evaluate_variables_strict(&mut [var("a", "#nope")]).unwrap_err();
        assert!(e.contains("nope") && !e.contains("circle"), "{e}");
    }

    #[test]
    fn test_smart_unit_neighbor_inference() {
        // "5+15mm" -> 5 assumes mm because next unit is mm
        let res = eval_cad_expression("5+15mm", &[], false).unwrap();
        assert!((res - 20.0).abs() < 1e-9);

        // "15mm + 5" -> 5 assumes mm because previous unit is mm
        let res2 = eval_cad_expression("15mm + 5", &[], false).unwrap();
        assert!((res2 - 20.0).abs() < 1e-9);

        // "2 + 3in" -> 2 assumes in because next is in: (2 + 3) * 25.4 = 127.0
        let res3 = eval_cad_expression("2 + 3in", &[], false).unwrap();
        assert!((res3 - 127.0).abs() < 1e-9);
    }

    #[test]
    fn test_cad_shorthand_fraction_with_variable() {
        // "#variable1*5mm+5/2in" with variable1 = 2.0
        // 2.0 * 5.0 mm = 10.0 mm
        // 5 / 2 in = 2.5 * 25.4 mm = 63.5 mm
        // total = 10.0 + 63.5 = 73.5 mm
        let vars = vec![("variable1".to_string(), 2.0)];
        let res = eval_cad_expression("#variable1*5mm+5/2in", &vars, false).unwrap();
        assert!((res - 73.5).abs() < 1e-9);
    }

    #[test]
    fn test_unit_conversions() {
        // "10mm + 1in" = 10.0 + 25.4 = 35.4 mm
        let res = eval_cad_expression("10mm + 1in", &[], false).unwrap();
        assert!((res - 35.4).abs() < 1e-9);

        // "1cm + 1m" = 10.0 + 1000.0 = 1010.0 mm
        let res2 = eval_cad_expression("1cm + 1m", &[], false).unwrap();
        assert!((res2 - 1010.0).abs() < 1e-9);
    }

    #[test]
    fn test_functions_and_angles() {
        let res_sin = eval_cad_expression("sin(30)", &[], true).unwrap();
        assert!((res_sin - 0.5).abs() < 1e-9);

        let res_cos = eval_cad_expression("cos(60 deg)", &[], false).unwrap();
        assert!((res_cos - 0.5).abs() < 1e-9);

        let res_sqrt = eval_cad_expression("sqrt(16) * 2mm", &[], false).unwrap();
        assert!((res_sqrt - 8.0).abs() < 1e-9);

        let res_min = eval_cad_expression("min(10mm, 1in)", &[], false).unwrap();
        assert!((res_min - 10.0).abs() < 1e-9);
    }

    #[test]
    fn test_variable_table_sequential_evaluation() {
        let mut vars = vec![
            StudioVariable {
                name: "width".to_string(),
                expression: "50mm".to_string(),
                value_mm: 0.0,
                is_angle: false,
                configurable: false,
            },
            StudioVariable {
                name: "half_width".to_string(),
                expression: "#width / 2 + 5mm".to_string(),
                value_mm: 0.0,
                is_angle: false,
                configurable: false,
            },
        ];
        evaluate_variable_table(&mut vars);
        assert!((vars[0].value_mm - 50.0).abs() < 1e-9);
        assert!((vars[1].value_mm - 30.0).abs() < 1e-9);
    }

    #[test]
    fn test_leading_equals_and_var_formats() {
        let vars_with_hash = vec![("#var1".to_string(), 10.0)];
        let vars_without_hash = vec![("var1".to_string(), 10.0)];

        for vars in [&vars_with_hash, &vars_without_hash] {
            let res1 = eval_cad_expression("=#var1", vars, false).unwrap();
            assert!((res1 - 10.0).abs() < 1e-9);

            let res2 = eval_cad_expression("=var1", vars, false).unwrap();
            assert!((res2 - 10.0).abs() < 1e-9);

            let res3 = eval_cad_expression("#var1", vars, false).unwrap();
            assert!((res3 - 10.0).abs() < 1e-9);

            let res4 = eval_cad_expression("var1", vars, false).unwrap();
            assert!((res4 - 10.0).abs() < 1e-9);

            let res5 = eval_cad_expression("= #var1 * 2 + 5mm", vars, false).unwrap();
            assert!((res5 - 25.0).abs() < 1e-9);
        }
    }

    #[test]
    fn test_boolean_and_dropdown_metadata_expressions() {
        assert_eq!(eval_cad_expression("true", &[], false).unwrap(), 1.0);
        assert_eq!(eval_cad_expression("false", &[], false).unwrap(), 0.0);
        assert_eq!(eval_cad_expression("= TRUE", &[], false).unwrap(), 1.0);
        assert_eq!(eval_cad_expression("False", &[], false).unwrap(), 0.0);
        assert_eq!(eval_cad_expression("1 /*bool*/", &[], false).unwrap(), 1.0);
        assert_eq!(eval_cad_expression("10mm /*opts:Small=10mm,Large=20mm*/", &[], false).unwrap(), 10.0);
        assert_eq!(eval_cad_expression("/*prefix*/ 25.4mm /*suffix*/", &[], false).unwrap(), 25.4);
        assert_eq!(eval_cad_expression("true /*bool*/", &[], false).unwrap(), 1.0);
    }
}
