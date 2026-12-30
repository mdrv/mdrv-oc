// ===========================================================================
// quota/path.rs — the small query language a spec uses to read a response.
//
// A *path* is dot-separated keys with numeric segments for array indexes:
// `data.limits.0.percentage`, `quota_snapshots.premium_interactions`.
// A *base* narrows a window to one array element: `{ path = "data.limits",
// where = { type = "TOKENS_LIMIT" } }` picks the first element whose fields
// all compare equal.
//
// When an API reports remainders instead of a percentage, a spec computes it
// with an *expression* — `+ - * / ( )` over named numbers, and nothing else.
// Keeping this to arithmetic is deliberate: a spec stays data, readable at a
// glance, and cannot grow into a scripting language.
// ===========================================================================

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

/// Where a window reads its fields from: a path plus an optional equality
/// filter over the elements of an array.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Base {
    pub path: String,
    #[serde(default, rename = "where")]
    pub filter: BTreeMap<String, Value>,
}

/// Look up a dotted path. Missing keys, bad indexes and paths through
/// scalars all come back as `None` — a spec author decides what is fatal.
pub fn get<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(root, |value, seg| match value {
        Value::Object(map) => map.get(seg),
        Value::Array(items) => seg.parse::<usize>().ok().and_then(|i| items.get(i)),
        _ => None,
    })
}

/// Resolve a window's `base`: the value at `path`, narrowed to the first
/// array element that matches every entry of `where`.
pub fn select<'a>(root: &'a Value, base: &Base) -> Option<&'a Value> {
    let value = get(root, &base.path)?;
    if base.filter.is_empty() {
        return Some(value);
    }
    value
        .as_array()?
        .iter()
        .find(|element| matches(element, &base.filter))
}

fn matches(element: &Value, filter: &BTreeMap<String, Value>) -> bool {
    element.is_object()
        && filter
            .iter()
            .all(|(key, want)| element.get(key).is_some_and(|got| values_equal(got, want)))
}

/// JSON equality, with numbers compared by value so `3`, `3.0` and a TOML
/// integer all match.
pub fn values_equal(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

/// A response value as a number: JSON numbers, and numeric strings
/// (`"6000"`, `"94.4%"`) — some APIs quote their figures.
pub fn number(value: &Value) -> Option<f64> {
    if let Some(n) = value.as_f64() {
        return Some(n);
    }
    value
        .as_str()
        .and_then(|s| s.trim().trim_end_matches('%').trim().parse().ok())
}

// ---------------------------------------------------------------------------
// Arithmetic expressions
// ---------------------------------------------------------------------------

/// A parsed `used_pct = { expr = "100 * (1 - total / (plan + exchanged))" }`.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Num(f64),
    Var(String),
    Neg(Box<Expr>),
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    Div(Box<Expr>, Box<Expr>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalError {
    UnknownVariable(String),
    DivideByZero,
}

impl std::fmt::Display for EvalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EvalError::UnknownVariable(name) => write!(f, "unknown variable `{name}`"),
            EvalError::DivideByZero => write!(f, "division by zero"),
        }
    }
}

impl Expr {
    pub fn parse(src: &str) -> Result<Expr, String> {
        let tokens = tokenize(src)?;
        let mut parser = Parser {
            tokens: &tokens,
            pos: 0,
        };
        let expr = parser.expr()?;
        if parser.pos != tokens.len() {
            return Err(format!("unexpected {}", tokens[parser.pos]));
        }
        Ok(expr)
    }

    pub fn eval(&self, vars: &BTreeMap<String, f64>) -> Result<f64, EvalError> {
        match self {
            Expr::Num(n) => Ok(*n),
            Expr::Var(name) => vars
                .get(name)
                .copied()
                .ok_or_else(|| EvalError::UnknownVariable(name.clone())),
            Expr::Neg(inner) => Ok(-inner.eval(vars)?),
            Expr::Add(a, b) => Ok(a.eval(vars)? + b.eval(vars)?),
            Expr::Sub(a, b) => Ok(a.eval(vars)? - b.eval(vars)?),
            Expr::Mul(a, b) => Ok(a.eval(vars)? * b.eval(vars)?),
            Expr::Div(a, b) => {
                let d = b.eval(vars)?;
                if d == 0.0 {
                    return Err(EvalError::DivideByZero);
                }
                Ok(a.eval(vars)? / d)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Tok<'a> {
    Num(f64),
    Ident(&'a str),
    Op(char),
}

impl std::fmt::Display for Tok<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tok::Num(n) => write!(f, "number {n}"),
            Tok::Ident(s) => write!(f, "`{s}`"),
            Tok::Op(c) => write!(f, "`{c}`"),
        }
    }
}

fn tokenize(src: &str) -> Result<Vec<Tok<'_>>, String> {
    let mut tokens = Vec::new();
    let mut rest = src;
    while !rest.is_empty() {
        let first = rest.chars().next().expect("non-empty");
        if first.is_whitespace() {
            rest = &rest[first.len_utf8()..];
        } else if first.is_ascii_digit() || first == '.' {
            let end = rest
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(rest.len());
            let (text, tail) = rest.split_at(end);
            let n: f64 = text.parse().map_err(|_| format!("bad number {text:?}"))?;
            tokens.push(Tok::Num(n));
            rest = tail;
        } else if first.is_ascii_alphabetic() || first == '_' {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            let (text, tail) = rest.split_at(end);
            tokens.push(Tok::Ident(text));
            rest = tail;
        } else if "+-*/()".contains(first) {
            tokens.push(Tok::Op(first));
            rest = &rest[first.len_utf8()..];
        } else {
            return Err(format!("unexpected character {first:?}"));
        }
    }
    Ok(tokens)
}

/// Recursive descent over `expr := term (('+'|'-') term)*`,
/// `term := unary (('*'|'/') unary)*`, `unary := '-' unary | primary`.
struct Parser<'a, 'b> {
    tokens: &'a [Tok<'b>],
    pos: usize,
}

impl<'a, 'b> Parser<'a, 'b> {
    fn peek(&self) -> Option<Tok<'b>> {
        self.tokens.get(self.pos).copied()
    }

    fn eat_op(&mut self, op: char) -> bool {
        if self.peek() == Some(Tok::Op(op)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expr(&mut self) -> Result<Expr, String> {
        let mut left = self.term()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Op('+')) => '+',
                Some(Tok::Op('-')) => '-',
                _ => return Ok(left),
            };
            self.pos += 1;
            let right = self.term()?;
            left = if op == '+' {
                Expr::Add(Box::new(left), Box::new(right))
            } else {
                Expr::Sub(Box::new(left), Box::new(right))
            };
        }
    }

    fn term(&mut self) -> Result<Expr, String> {
        let mut left = self.unary()?;
        loop {
            if self.eat_op('*') {
                left = Expr::Mul(Box::new(left), Box::new(self.unary()?));
            } else if self.eat_op('/') {
                left = Expr::Div(Box::new(left), Box::new(self.unary()?));
            } else {
                return Ok(left);
            }
        }
    }

    fn unary(&mut self) -> Result<Expr, String> {
        if self.eat_op('-') {
            return Ok(Expr::Neg(Box::new(self.unary()?)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Some(Tok::Num(n)) => {
                self.pos += 1;
                Ok(Expr::Num(n))
            }
            Some(Tok::Ident(name)) => {
                self.pos += 1;
                Ok(Expr::Var(name.to_owned()))
            }
            Some(Tok::Op('(')) => {
                self.pos += 1;
                let inner = self.expr()?;
                if !self.eat_op(')') {
                    return Err("missing `)`".into());
                }
                Ok(inner)
            }
            Some(other) => Err(format!("unexpected {other}")),
            None => Err("unexpected end of expression".into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    #[test]
    fn get_walks_objects_and_arrays() {
        let root = json!({ "data": { "limits": [{ "percentage": 7 }, { "percentage": 91 }] } });
        assert_eq!(get(&root, "data.limits.0.percentage"), Some(&json!(7)));
        assert_eq!(get(&root, "data.limits.1.percentage"), Some(&json!(91)));
        assert_eq!(get(&root, "data.limits.2.percentage"), None);
        assert_eq!(get(&root, "data.limits.x.percentage"), None);
        assert_eq!(get(&root, "data.limits.percentage"), None);
        assert_eq!(get(&root, "nope"), None);
        assert_eq!(get(&root, ""), None);
    }

    #[test]
    fn select_filters_by_every_where_entry() {
        let root = json!({ "limits": [
            { "type": "TIME_LIMIT", "unit": 5 },
            { "type": "CREDIT_LIMIT", "unit": 3 },
            { "type": "CREDIT_LIMIT", "unit": 6 },
        ]});
        let pick = |filter: Value| {
            select(
                &root,
                &Base {
                    path: "limits".into(),
                    filter: serde_json::from_value(filter).unwrap(),
                },
            )
        };
        assert_eq!(
            pick(json!({ "type": "CREDIT_LIMIT" })).unwrap()["unit"],
            json!(3)
        );
        assert_eq!(
            pick(json!({ "type": "CREDIT_LIMIT", "unit": 6 })).unwrap()["unit"],
            json!(6)
        );
        assert!(pick(json!({ "type": "TOKENS_LIMIT" })).is_none());
        assert!(
            select(
                &root,
                &Base {
                    path: "limits".into(),
                    filter: BTreeMap::new(),
                }
            )
            .unwrap()
            .is_array()
        );
        assert!(
            select(
                &root,
                &Base {
                    path: "limits.0".into(),
                    filter: [("type".to_owned(), json!("TIME_LIMIT"))].into(),
                }
            )
            .is_none(),
            "a where filter needs an array"
        );
    }

    #[test]
    fn numbers_compare_by_value_and_strings_parse() {
        assert!(values_equal(&json!(3), &json!(3.0)));
        assert!(!values_equal(&json!(3), &json!("3")));
        assert_eq!(number(&json!(3)), Some(3.0));
        assert_eq!(number(&json!("6000")), Some(6000.0));
        assert_eq!(number(&json!(" 94.4% ")), Some(94.4));
        assert_eq!(number(&json!("soon")), None);
        assert_eq!(number(&json!(null)), None);
    }

    #[test]
    fn expr_precedence_and_parentheses() {
        let vars: BTreeMap<String, f64> =
            [("used".to_owned(), 25.0), ("limit".to_owned(), 200.0)].into();
        let cases = [
            ("100 * used / limit", 12.5),
            ("100 * (used / limit)", 12.5),
            ("100 * (1 - used / limit)", 87.5),
            ("1 + 2 * 3", 7.0),
            ("(1 + 2) * 3", 9.0),
            ("-used / 2", -12.5),
            ("2 * -3", -6.0),
            ("limit - used - used", 150.0),
        ];
        for (src, want) in cases {
            assert_eq!(
                Expr::parse(src).unwrap().eval(&vars).unwrap(),
                want,
                "{src}"
            );
        }
    }

    #[test]
    fn expr_errors_are_specific() {
        let vars: BTreeMap<String, f64> = [("a".to_owned(), 1.0)].into();
        assert_eq!(
            Expr::parse("a + b").unwrap().eval(&vars),
            Err(EvalError::UnknownVariable("b".into()))
        );
        assert_eq!(
            Expr::parse("a / (a - 1)").unwrap().eval(&vars),
            Err(EvalError::DivideByZero)
        );
        assert_eq!(
            Expr::parse("a +"),
            Err("unexpected end of expression".into())
        );
        assert_eq!(Expr::parse("(a"), Err("missing `)`".into()));
        assert_eq!(Expr::parse("a $ b"), Err("unexpected character '$'".into()));
        assert_eq!(Expr::parse("1 2"), Err("unexpected number 2".into()));
        assert_eq!(Expr::parse("1..2"), Err("bad number \"1..2\"".into()));
    }
}
