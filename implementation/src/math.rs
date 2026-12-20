//! Math over decimals (`rust_decimal`, 28–29 significant digits), so decimal input computes exactly:
//! `0.1 + 0.2` is `0.3`. A result with no finite decimal form (`1/3`, `2^0.5`) is rounded to 28 digits.
//!
//! Two front ends share one parser and evaluator. A `#( … )` expression is parsed from its source,
//! with each `{…}` interpolation an operand of its own, so it can be checked before the program runs
//! ([`parse_expression`], [`operands`]). `math(input = "…")` interpolates its text first and then
//! parses the result.
//!
//! ```text
//! comparison := sum (("<" | "<=" | "==" | ">" | ">=") sum)?      1 or 0; does not chain
//! sum        := product (("+" | "-") product)*
//! product    := unary (("*" | "/" | "%") unary)*
//! unary      := "-" unary | power
//! power      := atom ("^" unary)?                                right-associative: 2^3^2 = 2^9
//! atom       := number | "{…}" | "pi" | "e" | "(" comparison ")" | name "(" arguments ")"
//! ```
//!
//! So `-2^2` is `-4` and `2^-1` is `0.5`. The functions are listed in [`FUNCTIONS`]. A list argument
//! is an insert key's name (`length(items)`) or an interpolation holding a list (`sum({scores})`).

use crate::interp::{get_interpdata, interpolate_inserts, value_to_string};
use crate::model::ProgramLoadContext;
use anyhow::{Result, anyhow};
use rand::Rng;
use rust_decimal::prelude::{FromPrimitive, MathematicalOps, ToPrimitive};
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{Map, Value};
use std::str::FromStr;

/// What a function takes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Takes {
    Nothing,
    /// This many values.
    Values(usize),
    /// One list.
    List,
    /// One list, or one or more values.
    ListOrValues,
}

/// Every math function and what it takes.
const FUNCTIONS: &[(&str, Takes)] = &[
    ("abs", Takes::Values(1)),
    ("ceil", Takes::Values(1)),
    ("clamp", Takes::Values(3)),
    ("exp", Takes::Values(1)),
    ("floor", Takes::Values(1)),
    ("length", Takes::List),
    ("log", Takes::Values(1)),
    ("max", Takes::ListOrValues),
    ("mean", Takes::ListOrValues),
    ("min", Takes::ListOrValues),
    ("rand", Takes::Nothing),
    ("randint", Takes::Values(2)),
    ("randn", Takes::Nothing),
    ("round", Takes::Values(1)),
    ("sign", Takes::Values(1)),
    ("sum", Takes::ListOrValues),
    ("trunc", Takes::Values(1)),
];

/// The function names, for syntax highlighting and messages.
pub fn function_names() -> impl Iterator<Item = &'static str> {
    FUNCTIONS.iter().map(|(name, _)| *name)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CmpOp {
    Lt,
    Le,
    Eq,
    Gt,
    Ge,
}

/// A parsed math expression.
#[derive(Clone, Debug)]
pub enum Expr {
    Num(Decimal),
    Pi,
    E,
    /// A `{…}` interpolation, as written.
    Interp(String),
    /// An insert key named bare: only a list argument (`length(items)`).
    Name(String),
    Neg(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Cmp(CmpOp, Box<Expr>, Box<Expr>),
    Call(&'static str, Vec<Expr>),
}

/// What an operand of an expression must hold.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Number,
    List,
    /// The single argument of `min`, `max`, `sum` or `mean`: a list or a number.
    ListOrNumber,
}

/// An operand read from the inserts: a `{…}` interpolation or a bare list name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operand {
    Interp(String),
    Name(String),
}

/// Parses `#( … )` source, `{…}` interpolations included. Only the syntax is checked; operands are
/// read when it is evaluated.
pub fn parse_expression(source: &str) -> Result<Expr> {
    parse(source, true)
}

/// Every operand of `expr` with what it must hold.
pub fn operands(expr: &Expr) -> Vec<(Operand, Role)> {
    fn walk(expr: &Expr, role: Role, out: &mut Vec<(Operand, Role)>) {
        match expr {
            Expr::Interp(raw) => out.push((Operand::Interp(raw.clone()), role)),
            Expr::Name(name) => out.push((Operand::Name(name.clone()), role)),
            Expr::Neg(a) => walk(a, Role::Number, out),
            Expr::Bin(_, a, b) | Expr::Cmp(_, a, b) => {
                walk(a, Role::Number, out);
                walk(b, Role::Number, out);
            }
            Expr::Call(name, args) => {
                let takes = takes(name);
                for arg in args {
                    let role = match (takes, args.len()) {
                        (Takes::List, _) => Role::List,
                        (Takes::ListOrValues, 1) => Role::ListOrNumber,
                        _ => Role::Number,
                    };
                    walk(arg, role, out);
                }
            }
            Expr::Num(_) | Expr::Pi | Expr::E => {}
        }
    }
    let mut out = Vec::new();
    walk(expr, Role::Number, &mut out);
    out
}

/// Evaluates `#( … )` source against the inserts.
pub fn eval_expression(inserts: &Map<String, Value>, source: &str, ctx: &ProgramLoadContext) -> Result<Decimal> {
    eval(&parse_expression(source)?, &Env { inserts, ctx })
}

/// Evaluates `math(input = …)` text: interpolated as a whole, then parsed.
pub fn eval_math(inserts: &Map<String, Value>, input: &str, ctx: &ProgramLoadContext) -> Result<Decimal> {
    let text = value_to_string(&interpolate_inserts(inserts, input, ctx, true)?);
    eval(&parse(&text, false)?, &Env { inserts, ctx })
}

/// `eval_math` where a whole number is required (an index, a `range` bound).
pub fn eval_math_int(inserts: &Map<String, Value>, input: &str, ctx: &ProgramLoadContext) -> Result<i64> {
    whole_number(eval_math(inserts, input, ctx)?)
}

pub fn whole_number(value: Decimal) -> Result<i64> {
    if !value.fract().is_zero() {
        return Err(anyhow!("'{}' is not a whole number; round(…) makes one", format_number(value)));
    }
    value.to_i64().ok_or_else(|| anyhow!("'{}' is too large here", format_number(value)))
}

/// A result as the program sees it: no trailing zeros, no `.0` on a whole number, no `-0`.
pub fn format_number(value: Decimal) -> String {
    if value.is_zero() {
        return "0".to_string();
    }
    value.normalize().to_string()
}

fn takes(name: &str) -> Takes {
    FUNCTIONS.iter().find(|(n, _)| *n == name).map(|(_, t)| *t).unwrap_or(Takes::Nothing)
}

// --- Parsing -------------------------------------------------------------------------------------

fn parse(text: &str, interpolations: bool) -> Result<Expr> {
    let mut parser = Parser { text, pos: 0, interpolations };
    let expr = parser.comparison()?;
    reject_stray_names(&expr)?;
    parser.skip_ws();
    match parser.peek() {
        None => Ok(expr),
        Some(')') => Err(anyhow!("Unbalanced ')' in math '{text}'")),
        Some(c) => Err(anyhow!("Unexpected '{c}' in math '{text}'")),
    }
}

struct Parser<'a> {
    text: &'a str,
    pos: usize,
    /// Whether `{…}` is an operand (`#( … )`), rather than already interpolated away.
    interpolations: bool,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek().filter(|c| c.is_whitespace()) {
            self.pos += c.len_utf8();
        }
    }

    /// Consumes `token` (after whitespace) if it comes next.
    fn eat(&mut self, token: &str) -> bool {
        self.skip_ws();
        if self.text[self.pos..].starts_with(token) {
            self.pos += token.len();
            true
        } else {
            false
        }
    }

    fn comparison_op(&mut self) -> Result<Option<CmpOp>> {
        self.skip_ws();
        let rest = &self.text[self.pos..];
        let (op, len) = if rest.starts_with("<=") {
            (CmpOp::Le, 2)
        } else if rest.starts_with(">=") {
            (CmpOp::Ge, 2)
        } else if rest.starts_with("==") {
            (CmpOp::Eq, 2)
        } else if rest.starts_with('<') {
            (CmpOp::Lt, 1)
        } else if rest.starts_with('>') {
            (CmpOp::Gt, 1)
        } else if rest.starts_with('=') {
            return Err(anyhow!("'=' compares as '==' in math"));
        } else {
            return Ok(None);
        };
        self.pos += len;
        Ok(Some(op))
    }

    fn comparison(&mut self) -> Result<Expr> {
        let left = self.sum()?;
        let Some(op) = self.comparison_op()? else { return Ok(left) };
        let right = self.sum()?;
        if self.comparison_op()?.is_some() {
            return Err(anyhow!(
                "'{}' chains comparisons; compare once per parentheses and multiply the 1s and 0s, \
                 e.g. '(0 < x) * (x < 10)'",
                self.text.trim()
            ));
        }
        Ok(Expr::Cmp(op, Box::new(left), Box::new(right)))
    }

    fn sum(&mut self) -> Result<Expr> {
        let mut expr = self.product()?;
        loop {
            let op = if self.eat("+") {
                BinOp::Add
            } else if self.eat("-") {
                BinOp::Sub
            } else {
                return Ok(expr);
            };
            expr = Expr::Bin(op, Box::new(expr), Box::new(self.product()?));
        }
    }

    fn product(&mut self) -> Result<Expr> {
        let mut expr = self.unary()?;
        loop {
            let op = if self.eat("*") {
                BinOp::Mul
            } else if self.eat("/") {
                BinOp::Div
            } else if self.eat("%") {
                BinOp::Rem
            } else {
                return Ok(expr);
            };
            expr = Expr::Bin(op, Box::new(expr), Box::new(self.unary()?));
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.eat("-") {
            return Ok(Expr::Neg(Box::new(self.unary()?)));
        }
        self.power()
    }

    fn power(&mut self) -> Result<Expr> {
        let base = self.atom()?;
        if self.eat("^") {
            return Ok(Expr::Bin(BinOp::Pow, Box::new(base), Box::new(self.unary()?)));
        }
        Ok(base)
    }

    fn atom(&mut self) -> Result<Expr> {
        self.skip_ws();
        match self.peek() {
            Some(c) if c.is_ascii_digit() || c == '.' => {
                let start = self.pos;
                while self.peek().is_some_and(|c| c.is_ascii_digit() || c == '.') {
                    self.pos += 1;
                }
                Ok(Expr::Num(parse_number(&self.text[start..self.pos])?))
            }
            Some('{') if self.interpolations => Ok(Expr::Interp(self.interpolation()?)),
            Some('(') => {
                self.pos += 1;
                let expr = self.comparison()?;
                if !self.eat(")") {
                    return Err(anyhow!("Missing ')' in math '{}'", self.text));
                }
                Ok(expr)
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                let name = self.name();
                if self.eat("(") {
                    return self.call(&name);
                }
                Ok(match name.as_str() {
                    "pi" => Expr::Pi,
                    "e" => Expr::E,
                    _ => Expr::Name(name),
                })
            }
            Some(c) => Err(anyhow!("Unexpected '{c}' in math '{}'", self.text)),
            None => Err(anyhow!("Math expression '{}' is incomplete", self.text)),
        }
    }

    /// A `{…}` interpolation, braces matched by depth.
    fn interpolation(&mut self) -> Result<String> {
        let start = self.pos;
        let mut depth = 0usize;
        for (i, c) in self.text[start..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        self.pos = start + i + 1;
                        return Ok(self.text[start..self.pos].to_string());
                    }
                }
                _ => {}
            }
        }
        Err(anyhow!("Unclosed '{{' in math '{}'", self.text))
    }

    fn name(&mut self) -> String {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
            self.pos += 1;
        }
        self.text[start..self.pos].to_string()
    }

    /// The function `name` applied to its arguments, its `(` already consumed.
    fn call(&mut self, name: &str) -> Result<Expr> {
        let Some(&(name, takes)) = FUNCTIONS.iter().find(|(n, _)| *n == name) else {
            return Err(anyhow!(
                "Unknown math function '{name}'; the functions are {}",
                function_names().collect::<Vec<_>>().join(", ")
            ));
        };
        let mut args = Vec::new();
        if !self.eat(")") {
            loop {
                args.push(self.comparison()?);
                if self.eat(")") {
                    break;
                }
                if !self.eat(",") {
                    return Err(anyhow!("Expected ',' or ')' in the arguments of {name}(…)"));
                }
            }
        }
        let fits = match takes {
            Takes::Nothing => args.is_empty(),
            Takes::Values(n) => args.len() == n,
            Takes::List => args.len() == 1,
            Takes::ListOrValues => !args.is_empty(),
        };
        if !fits {
            return Err(anyhow!("{name}(…) takes {}", describe(takes)));
        }
        // A bare name is a list key, so it belongs only where a list does.
        let list_position = matches!(takes, Takes::List) || (takes == Takes::ListOrValues && args.len() == 1);
        for arg in &args {
            if let Expr::Name(key) = arg {
                if !list_position {
                    return Err(not_a_function_call(key));
                }
            } else {
                reject_stray_names(arg)?;
            }
        }
        Ok(Expr::Call(name, args))
    }
}

fn describe(takes: Takes) -> &'static str {
    match takes {
        Takes::Nothing => "no arguments",
        Takes::Values(1) => "one value",
        Takes::Values(2) => "two values",
        Takes::Values(3) => "three values",
        Takes::Values(_) => "values",
        Takes::List => "one list",
        Takes::ListOrValues => "one list, or one or more values",
    }
}

fn not_a_function_call(name: &str) -> anyhow::Error {
    anyhow!("'{name}' in math is not a number; interpolate a key as '{{{name}}}'")
}

/// A bare name anywhere but directly as a list argument.
fn reject_stray_names(expr: &Expr) -> Result<()> {
    match expr {
        Expr::Name(name) => Err(not_a_function_call(name)),
        Expr::Neg(a) => reject_stray_names(a),
        Expr::Bin(_, a, b) | Expr::Cmp(_, a, b) => {
            reject_stray_names(a)?;
            reject_stray_names(b)
        }
        // A call's own arguments were checked when it was parsed.
        _ => Ok(()),
    }
}

fn parse_number(text: &str) -> Result<Decimal> {
    Decimal::from_str(text).map_err(|_| match text.trim().parse::<f64>() {
        Ok(_) => anyhow!("'{text}' is out of range for math"),
        Err(_) => anyhow!("'{text}' is not a number"),
    })
}

// --- Evaluation ----------------------------------------------------------------------------------

struct Env<'a> {
    inserts: &'a Map<String, Value>,
    ctx: &'a ProgramLoadContext,
}

fn eval(expr: &Expr, env: &Env) -> Result<Decimal> {
    if let Expr::Name(name) = expr {
        return Err(not_a_function_call(name));
    }
    Ok(match expr {
        Expr::Num(n) => *n,
        Expr::Pi => Decimal::PI,
        Expr::E => Decimal::E,
        Expr::Interp(raw) => match interpolate_inserts(env.inserts, raw, env.ctx, true)? {
            Value::String(s) => parse_number(s.trim())?,
            other => return Err(anyhow!("'{raw}' holds {}, not a number", value_to_string(&other))),
        },
        Expr::Name(_) => unreachable!("handled above"),
        Expr::Neg(a) => -eval(a, env)?,
        Expr::Bin(op, a, b) => binary(*op, eval(a, env)?, eval(b, env)?)?,
        Expr::Cmp(op, a, b) => {
            let (a, b) = (eval(a, env)?, eval(b, env)?);
            let holds = match op {
                CmpOp::Lt => a < b,
                CmpOp::Le => a <= b,
                CmpOp::Eq => a == b,
                CmpOp::Gt => a > b,
                CmpOp::Ge => a >= b,
            };
            if holds { Decimal::ONE } else { Decimal::ZERO }
        }
        Expr::Call(name, args) => call(name, args, env)?,
    })
}

fn binary(op: BinOp, a: Decimal, b: Decimal) -> Result<Decimal> {
    let symbol = match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Rem => "%",
        BinOp::Pow => "^",
    };
    let too_large = || anyhow!("Math result is too large ({} {symbol} {})", format_number(a), format_number(b));
    match op {
        BinOp::Add => a.checked_add(b).ok_or_else(too_large),
        BinOp::Sub => a.checked_sub(b).ok_or_else(too_large),
        BinOp::Mul => a.checked_mul(b).ok_or_else(too_large),
        BinOp::Div | BinOp::Rem if b.is_zero() => Err(anyhow!("Division by zero in math")),
        BinOp::Div => a.checked_div(b).ok_or_else(too_large),
        BinOp::Rem => a.checked_rem(b).ok_or_else(too_large),
        BinOp::Pow => power(a, b),
    }
}

/// The numbers of a list argument: a key name or an interpolation holding a list.
fn list_values(arg: &Expr, env: &Env, function: &str) -> Result<Option<Vec<Decimal>>> {
    let (shown, value) = match arg {
        Expr::Name(key) => (key.clone(), get_interpdata(env.inserts, key, env.ctx, true)?),
        Expr::Interp(raw) => (raw.clone(), interpolate_inserts(env.inserts, raw, env.ctx, true)?),
        _ => return Ok(None),
    };
    let Value::Array(items) = value else {
        return match arg {
            Expr::Name(_) => Err(anyhow!("{function}() expects a list, but '{shown}' holds {}", value_to_string(&value))),
            _ => Ok(None),
        };
    };
    items
        .iter()
        .map(|item| match item {
            // List elements are strings, so numbers are read from their text.
            Value::String(s) => parse_number(s.trim()),
            other => Err(anyhow!("{function}() needs numbers, but '{shown}' holds {}", value_to_string(other))),
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

fn call(name: &str, args: &[Expr], env: &Env) -> Result<Decimal> {
    // `min`, `max`, `sum`, `mean`: one list, or the values themselves.
    let values = |args: &[Expr]| -> Result<Vec<Decimal>> {
        if let [arg] = args {
            if let Some(list) = list_values(arg, env, name)? {
                return Ok(list);
            }
        }
        args.iter().map(|arg| eval(arg, env)).collect()
    };
    let arg = |i: usize| eval(&args[i], env);
    Ok(match name {
        "length" => match &args[0] {
            Expr::Name(key) => match get_interpdata(env.inserts, key, env.ctx, true)? {
                Value::Array(items) => Decimal::from(items.len()),
                other => return Err(anyhow!("length() expects a list, but '{key}' holds {}", value_to_string(&other))),
            },
            Expr::Interp(raw) => match interpolate_inserts(env.inserts, raw, env.ctx, true)? {
                Value::Array(items) => Decimal::from(items.len()),
                other => return Err(anyhow!("length() expects a list, but '{raw}' holds {}", value_to_string(&other))),
            },
            _ => return Err(anyhow!("length(…) takes one list, e.g. length(items)")),
        },
        "min" | "max" => {
            let all = values(args)?;
            let picked = if name == "min" { all.into_iter().min() } else { all.into_iter().max() };
            picked.ok_or_else(|| anyhow!("{name}() of an empty list"))?
        }
        "sum" => values(args)?
            .into_iter()
            .try_fold(Decimal::ZERO, |acc, v| acc.checked_add(v))
            .ok_or_else(|| anyhow!("Math result is too large (sum)"))?,
        "mean" => {
            let all = values(args)?;
            if all.is_empty() {
                return Err(anyhow!("mean() of an empty list"));
            }
            let total = all
                .iter()
                .try_fold(Decimal::ZERO, |acc, v| acc.checked_add(*v))
                .ok_or_else(|| anyhow!("Math result is too large (mean)"))?;
            total / Decimal::from(all.len())
        }
        // Half away from zero, so round(2.5) is 3 and round(-2.5) is -3.
        "round" => arg(0)?.round_dp_with_strategy(0, RoundingStrategy::MidpointAwayFromZero),
        "floor" => arg(0)?.floor(),
        "ceil" => arg(0)?.ceil(),
        "trunc" => arg(0)?.trunc(),
        "abs" => arg(0)?.abs(),
        "sign" => {
            let v = arg(0)?;
            if v.is_zero() {
                Decimal::ZERO
            } else if v.is_sign_negative() {
                Decimal::NEGATIVE_ONE
            } else {
                Decimal::ONE
            }
        }
        "clamp" => {
            let (x, lo, hi) = (arg(0)?, arg(1)?, arg(2)?);
            if lo > hi {
                return Err(anyhow!("clamp(…) needs its low bound {} at most its high bound {}", format_number(lo), format_number(hi)));
            }
            x.max(lo).min(hi)
        }
        "log" => ln(arg(0)?)?,
        "exp" => {
            let x = arg(0)?;
            match x.checked_exp() {
                Some(value) => value,
                // e^x for very negative x is below the smallest step these decimals hold
                // (10^-28), so it rounds to 0 like any result past the 28th decimal place.
                None if x.is_sign_negative() => Decimal::ZERO,
                None => return Err(anyhow!("Math result is too large (exp({}))", format_number(x))),
            }
        }
        "rand" => uniform(),
        "randn" => standard_normal(),
        "randint" => {
            let (lo, hi) = (whole_number(arg(0)?)?, whole_number(arg(1)?)?);
            if lo > hi {
                return Err(anyhow!("randint(…) needs its low bound {lo} at most its high bound {hi}"));
            }
            Decimal::from(rand::thread_rng().gen_range(lo..=hi))
        }
        _ => return Err(anyhow!("Unknown math function '{name}'")),
    })
}

/// The natural logarithm, defined for positive `x`.
fn ln(x: Decimal) -> Result<Decimal> {
    if x <= Decimal::ZERO {
        return Err(anyhow!("log(…) needs a positive number, got {}", format_number(x)));
    }
    x.checked_ln().ok_or_else(|| anyhow!("log({}) is out of range", format_number(x)))
}

/// `a ^ b`: exact for a whole exponent, rounded to 28 digits for a fractional one.
fn power(a: Decimal, b: Decimal) -> Result<Decimal> {
    let shown = || format!("{} ^ {}", format_number(a), format_number(b));
    if b.fract().is_zero() {
        if a.is_zero() && b.is_sign_negative() {
            return Err(anyhow!("Division by zero in math ({})", shown()));
        }
        let exponent = b.to_i64().ok_or_else(|| anyhow!("Math exponent is too large ({})", shown()))?;
        return a.checked_powi(exponent).ok_or_else(|| anyhow!("Math result is too large ({})", shown()));
    }
    if a.is_sign_negative() {
        return Err(anyhow!("A negative number has no real fractional power ({})", shown()));
    }
    a.checked_powd(b).ok_or_else(|| anyhow!("Math result is too large ({})", shown()))
}

/// Uniform in [0, 1), over every 28-digit decimal: a uniform integer below 10^28, scaled.
fn uniform() -> Decimal {
    let n = rand::thread_rng().gen_range(0..10u128.pow(28));
    Decimal::from_i128_with_scale(n as i128, 28)
}

/// A standard normal sample (Box–Muller).
fn standard_normal() -> Decimal {
    let mut rng = rand::thread_rng();
    let u1: f64 = 1.0 - rng.gen_range(0.0..1.0); // (0, 1], so ln(u1) is finite
    let u2: f64 = rng.gen_range(0.0..1.0);
    let z = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos();
    Decimal::from_f64(z).unwrap_or(Decimal::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx() -> ProgramLoadContext {
        ProgramLoadContext::new(std::path::PathBuf::from("/tmp/math_test.ie"), None).unwrap()
    }

    fn eval_with(inserts: Map<String, Value>, expr: &str) -> String {
        match eval_math(&inserts, expr, &ctx()) {
            Ok(value) => format_number(value),
            Err(e) => format!("error: {e}"),
        }
    }

    fn eval(expr: &str) -> String {
        eval_with(Map::new(), expr)
    }

    fn expression(inserts: Value, source: &str) -> String {
        match eval_expression(inserts.as_object().unwrap(), source, &ctx()) {
            Ok(value) => format_number(value),
            Err(e) => format!("error: {e}"),
        }
    }

    #[test]
    fn decimals_compute_exactly_and_print_plainly() {
        assert_eq!(eval("0.1 + 0.2"), "0.3");
        assert_eq!(eval("1.5 + 1.5"), "3");
        assert_eq!(eval("1 / 3"), "0.3333333333333333333333333333");
        assert_eq!(eval("round(1 / 3 * 1000) / 1000"), "0.333");
        assert_eq!(eval("round(2.5)"), "3");
        assert_eq!(eval("round(-2.5)"), "-3");
        assert_eq!(eval("0 * -1"), "0");
        assert_eq!(eval("7 % 3"), "1");
        assert_eq!(eval("10 - 2 - 3"), "5");
        assert_eq!(eval("2 * (3 + 4)"), "14");
    }

    #[test]
    fn powers_bind_right_and_tighter_than_negation() {
        assert_eq!(eval("2 ^ 10"), "1024");
        assert_eq!(eval("2 ^ 3 ^ 2"), "512");
        assert_eq!(eval("-2 ^ 2"), "-4");
        assert_eq!(eval("(-2) ^ 2"), "4");
        assert_eq!(eval("2 ^ -1"), "0.5");
        assert_eq!(eval("2 * -3"), "-6");
        assert!(eval("4 ^ 0.5").starts_with('2'), "{}", eval("4 ^ 0.5"));
        assert!(eval("(-4) ^ 0.5").starts_with("error"));
        assert!(eval("10 ^ 40").starts_with("error"));
    }

    #[test]
    fn comparisons_yield_one_or_zero_and_do_not_chain() {
        assert_eq!(eval("3 < 4"), "1");
        assert_eq!(eval("3 >= 4"), "0");
        assert_eq!(eval("0.1 + 0.2 == 0.3"), "1");
        assert_eq!(eval("1 + 2 <= 3"), "1");
        assert_eq!(eval("(0 < 5) * (5 < 10)"), "1");
        assert!(eval("0 < 5 < 10").contains("chains comparisons"));
        assert!(eval("1 = 1").contains("'=='"));
    }

    #[test]
    fn functions_and_constants() {
        let mut inserts = Map::new();
        inserts.insert("items".to_string(), json!(["3", "1.5", "2"]));
        assert_eq!(eval_with(inserts.clone(), "length(items) + max(items)"), "6");
        assert_eq!(eval_with(inserts.clone(), "min(items)"), "1.5");
        assert_eq!(eval_with(inserts.clone(), "sum(items)"), "6.5");
        assert_eq!(eval_with(inserts, "round(mean(items) * 1000) / 1000"), "2.167");
        assert_eq!(eval("max(1, 2 + 5, 3)"), "7");
        assert_eq!(eval("sum(1, 2, 3)"), "6");
        assert_eq!(eval("mean(1, 2)"), "1.5");
        assert_eq!(eval("sign(-0.5)"), "-1");
        assert_eq!(eval("abs(-2.5)"), "2.5");
        assert_eq!(eval("floor(-2.5)"), "-3");
        assert_eq!(eval("ceil(2.1)"), "3");
        assert_eq!(eval("trunc(-2.7)"), "-2");
        assert_eq!(eval("clamp(12, 0, 10)"), "10");
        assert_eq!(eval("clamp(-1, 0, 10)"), "0");
        assert!(eval("clamp(5, 10, 0)").contains("low bound"));
        assert_eq!(eval("round(pi * 100) / 100"), "3.14");
        assert_eq!(eval("round(e * 100) / 100"), "2.72");
        assert_eq!(eval("log(1)"), "0");
        assert_eq!(eval("round(exp(1) * 1000) / 1000"), "2.718");
        assert_eq!(eval("exp(-100)"), "0");
        assert!(eval("exp(100)").starts_with("error"));
        assert!(eval("log(0)").contains("positive"));
        for _ in 0..200 {
            let r = Decimal::from_str(&eval("rand()")).unwrap();
            assert!(r >= Decimal::ZERO && r < Decimal::ONE, "{r}");
            let n = Decimal::from_str(&eval("randint(1, 3)")).unwrap();
            assert!(n >= Decimal::ONE && n <= Decimal::from(3) && n.fract().is_zero(), "{n}");
        }
        assert!(eval("randint(1.5, 3)").contains("whole number"));
        assert!(Decimal::from_str(&eval("randn()")).is_ok());
        assert!(eval("rand(1)").contains("no arguments"));
        assert!(eval("clamp(1, 2)").contains("three values"));
        assert!(eval("foo(1)").contains("Unknown math function"));
    }

    #[test]
    fn expressions_read_each_interpolation_as_an_operand() {
        let inserts = json!({"z": "2", "scores": ["1", "2", "3"], "who": "ann"});
        assert_eq!(expression(inserts.clone(), "3 + {z}"), "5");
        assert_eq!(expression(inserts.clone(), "sum({scores}) / length({scores})"), "2");
        assert_eq!(expression(inserts.clone(), "max(scores)"), "3");
        assert!(expression(inserts.clone(), "{scores} + 1").contains("not a number"));
        assert!(expression(inserts, "{who} + 1").contains("not a number"));
        let parsed = parse_expression("clamp({x}, 0, max(limits)) + sum({ys})").unwrap();
        assert_eq!(
            operands(&parsed),
            [
                (Operand::Interp("{x}".to_string()), Role::Number),
                (Operand::Name("limits".to_string()), Role::ListOrNumber),
                (Operand::Interp("{ys}".to_string()), Role::ListOrNumber),
            ]
        );
        assert!(parse_expression("1 + x").unwrap_err().to_string().contains("'{x}'"));
    }

    #[test]
    fn errors_are_reported_not_turned_into_numbers() {
        assert!(eval("1 / 0").contains("Division by zero"));
        assert!(eval("1 +").starts_with("error"));
        assert!(eval("(1 + 2").contains("Missing ')'"));
        assert!(eval("1 + 2)").contains("Unbalanced"));
        assert!(eval("x + 1").contains("interpolate"));
    }
}
