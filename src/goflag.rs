//! Command-line flags parsed and reported the way Go's flag package does,
//! so scripts and service files written for the Go version keep working
//! and see the same messages.

use std::collections::BTreeMap;
use std::io::Write;

#[derive(Clone, Debug)]
pub enum Val {
    Bool(bool),
    Str(String),
    Int(i64),
    Float(f64),
}

struct Flag {
    usage: String,
    val: Val,
    default: Val,
}

pub struct FlagSet {
    name: String,
    flags: BTreeMap<String, Flag>,
    pub args: Vec<String>,
    visited: Vec<String>,
}

pub const ERR_HELP: &str = "flag: help requested";

fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// strconv.ParseInt(s, 0, 64), with Go's reason for a failure.
fn parse_int(s: &str) -> Result<i64, &'static str> {
    let (neg, body) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (base, digits) = if let Some(r) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        (16, r)
    } else if let Some(r) = body.strip_prefix("0b").or_else(|| body.strip_prefix("0B")) {
        (2, r)
    } else if let Some(r) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
        (8, r)
    } else if body.len() > 1 && body.starts_with('0') {
        (8, &body[1..])
    } else {
        (10, body)
    };
    let digits: String = digits.chars().filter(|c| *c != '_').collect();
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(base)) {
        return Err("parse error");
    }
    let mag = u128::from_str_radix(&digits, base).map_err(|_| "value out of range")?;
    let v: i128 = if neg { -(mag as i128) } else { mag as i128 };
    if v < i64::MIN as i128 || v > i64::MAX as i128 {
        return Err("value out of range");
    }
    Ok(v as i64)
}

/// strconv.ParseFloat(s, 64).
fn parse_float(s: &str) -> Result<f64, &'static str> {
    let t = s.to_ascii_lowercase();
    let t = t.strip_prefix('+').unwrap_or(&t).to_string();
    match t.as_str() {
        "inf" | "infinity" => return Ok(f64::INFINITY),
        "-inf" | "-infinity" => return Ok(f64::NEG_INFINITY),
        "nan" => return Ok(f64::NAN),
        _ => {}
    }
    if t.is_empty() || !t.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | '-' | '+' | '_')) {
        return Err("parse error");
    }
    let v: f64 = t.replace('_', "").parse().map_err(|_| "parse error")?;
    if v.is_infinite() {
        return Err("value out of range");
    }
    Ok(v)
}

impl FlagSet {
    pub fn new(name: &str) -> FlagSet {
        FlagSet { name: name.into(), flags: BTreeMap::new(), args: Vec::new(), visited: Vec::new() }
    }

    pub fn add(&mut self, name: &str, default: Val, usage: &str) {
        self.flags.insert(name.into(), Flag { usage: usage.into(), val: default.clone(), default });
    }

    pub fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        let f = self.flags.get_mut(name).ok_or_else(|| format!("no such flag -{}", name))?;
        f.val = match &f.val {
            Val::Bool(_) => Val::Bool(parse_bool(value).ok_or("parse error")?),
            Val::Str(_) => Val::Str(value.into()),
            Val::Int(_) => Val::Int(parse_int(value)?),
            Val::Float(_) => Val::Float(parse_float(value)?),
        };
        if !self.visited.iter().any(|v| v == name) {
            self.visited.push(name.into());
        }
        Ok(())
    }

    pub fn visited(&self, name: &str) -> bool {
        self.visited.iter().any(|v| v == name)
    }

    pub fn bool(&self, n: &str) -> bool {
        matches!(self.flags[n].val, Val::Bool(true))
    }
    pub fn str(&self, n: &str) -> String {
        match &self.flags[n].val {
            Val::Str(s) => s.clone(),
            _ => String::new(),
        }
    }
    pub fn int(&self, n: &str) -> i64 {
        match self.flags[n].val {
            Val::Int(i) => i,
            _ => 0,
        }
    }
    pub fn float(&self, n: &str) -> f64 {
        match self.flags[n].val {
            Val::Float(f) => f,
            _ => 0.0,
        }
    }

    fn failf(&self, msg: String) -> String {
        let mut e = std::io::stderr();
        let _ = writeln!(e, "{}", msg);
        self.usage();
        msg
    }

    pub fn usage(&self) {
        let mut e = std::io::stderr();
        let _ = write!(e, "Usage of {}:\n{}", self.name, self.defaults());
    }

    /// flag.PrintDefaults.
    pub fn defaults(&self) -> String {
        let mut out = String::new();
        for (name, f) in &self.flags {
            let mut line = format!("  -{}", name);
            let (mut tname, usage) = unquote_usage(f);
            if !tname.is_empty() {
                line.push(' ');
                line.push_str(&tname);
            }
            if line.len() <= 4 {
                line.push('\t');
            } else {
                line.push_str("\n    \t");
            }
            line.push_str(&usage.replace('\n', "\n    \t"));
            let zero = match &f.default {
                Val::Bool(b) => !*b,
                Val::Str(s) => s.is_empty(),
                Val::Int(i) => *i == 0,
                Val::Float(x) => *x == 0.0,
            };
            if !zero {
                match &f.default {
                    Val::Str(s) => line.push_str(&format!(" (default {})", crate::goquote::q(s))),
                    Val::Int(i) => line.push_str(&format!(" (default {})", i)),
                    Val::Float(x) => line.push_str(&format!(" (default {})", go_float(*x))),
                    Val::Bool(_) => line.push_str(" (default true)"),
                }
            }
            tname.clear();
            out.push_str(&line);
            out.push('\n');
        }
        out
    }

    /// Parses args; returns Err(ERR_HELP) for -h and -help.
    pub fn parse(&mut self, args: &[String]) -> Result<(), String> {
        let mut i = 0;
        while i < args.len() {
            let s = &args[i];
            if s.len() < 2 || !s.starts_with('-') {
                break;
            }
            let mut minus = 1;
            if s.as_bytes()[1] == b'-' {
                minus = 2;
                if s.len() == 2 {
                    i += 1;
                    break;
                }
            }
            let name_full = &s[minus..];
            if name_full.is_empty() || name_full.starts_with('-') || name_full.starts_with('=') {
                return Err(self.failf(format!("bad flag syntax: {}", s)));
            }
            i += 1;
            let (name, value) = match name_full.split_once('=') {
                Some((n, v)) => (n.to_string(), Some(v.to_string())),
                None => (name_full.to_string(), None),
            };
            let is_bool = match self.flags.get(&name) {
                Some(f) => matches!(f.val, Val::Bool(_)),
                None => {
                    if name == "help" || name == "h" {
                        self.usage();
                        return Err(ERR_HELP.into());
                    }
                    return Err(self.failf(format!("flag provided but not defined: -{}", name)));
                }
            };
            if is_bool {
                let v = value.unwrap_or_else(|| "true".into());
                if self.set(&name, &v).is_err() {
                    return Err(self.failf(format!("invalid boolean value {} for -{}: parse error", crate::goquote::q(&v), name)));
                }
            } else {
                let v = match value {
                    Some(v) => v,
                    None => {
                        if i < args.len() {
                            i += 1;
                            args[i - 1].clone()
                        } else {
                            return Err(self.failf(format!("flag needs an argument: -{}", name)));
                        }
                    }
                };
                if let Err(e) = self.set(&name, &v) {
                    return Err(self.failf(format!("invalid value {} for flag -{}: {}", crate::goquote::q(&v), name, e)));
                }
            }
        }
        self.args = args[i..].to_vec();
        Ok(())
    }
}

/// flag.UnquoteUsage: a back-quoted word in the usage names the value.
fn unquote_usage(f: &Flag) -> (String, String) {
    let u = &f.usage;
    if let Some(a) = u.find('`') {
        if let Some(b) = u[a + 1..].find('`') {
            let name = u[a + 1..a + 1 + b].to_string();
            let usage = format!("{}{}{}", &u[..a], name, &u[a + 1 + b + 1..]);
            return (name, usage);
        }
    }
    let t = match f.val {
        Val::Bool(_) => "",
        Val::Str(_) => "string",
        Val::Int(_) => "int",
        Val::Float(_) => "float",
    };
    (t.into(), u.clone())
}

/// %v of a float64.
pub fn go_float(x: f64) -> String {
    if x == x.trunc() && x.abs() < 1e21 {
        return format!("{}", x as i64);
    }
    let s = format!("{}", x);
    if x.abs() < 1e-4 || x.abs() >= 1e21 {
        return format!("{:e}", x).replace("e-", "e-0").replace("e-00", "e-0");
    }
    s
}
