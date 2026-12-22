//! Bounded literal diagnostics for Saved Messages and in-process legacy plugin APIs.
//! No names are resolved and no command, Python source or object is invoked.
use std::fmt;

pub const MAX_BYTES: usize = 512;
const MAX_DEPTH: u8 = 16;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Error {
    Command,
    Expression,
    Limit,
    DivisionByZero,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Command => "only version and echo of simple literal text are allowed",
            Self::Expression => {
                "only a literal, simple numeric arithmetic, print(value) or return value is allowed"
            }
            Self::Limit => "diagnostic input, nesting or numeric range exceeds the limit",
            Self::DivisionByZero => "division by zero",
        })
    }
}

impl std::error::Error for Error {}

impl Error {
    /// Historical text-returning APIs report an error in-band. Never echo input or a traceback.
    pub fn report(self) -> String {
        let kind = match self {
            Self::Command | Self::Expression => "PermissionError",
            Self::Limit => "ValueError",
            Self::DivisionByZero => "ZeroDivisionError",
        };
        format!("{kind}: {self}")
    }
}

fn line(input: &str, syntax: Error) -> Result<&str, Error> {
    if input.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    if input.chars().any(char::is_control) {
        return Err(syntax);
    }
    Ok(input.trim_matches(' '))
}

/// A version identifier or a single echo of literal words. Neither form consults the host.
pub fn shell(input: &str) -> Result<String, Error> {
    let input = line(input, Error::Command)?;
    match input {
        "version" | "rustmaid --version" | "pagermaid --version" => {
            Ok(format!("RustMaid {}", env!("CARGO_PKG_VERSION")))
        }
        "echo" => Ok(String::new()),
        _ => {
            let tail = input
                .strip_prefix("echo ")
                .ok_or(Error::Command)?
                .trim_start_matches(' ');
            let quoted = tail.starts_with(['\'', '"']);
            let body = if quoted {
                unquote(tail).ok_or(Error::Command)?
            } else {
                tail
            };
            if body.starts_with('-')
                || !body
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | ',' | '_' | '-'))
            {
                return Err(Error::Command);
            }
            // execute() historically stripped stdout and shlex split unquoted words.
            Ok(if quoted {
                body.trim_matches(' ').to_owned()
            } else {
                body.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
            })
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Value {
    Integer(i64),
    Float(f64),
    Boolean(bool),
    Text(String),
    None,
}

impl Value {
    fn printed(self) -> String {
        match self {
            Self::Integer(n) => n.to_string(),
            Self::Float(n) => {
                // Python spells small exponents as e-05 and positive ones as e+16.
                let value = format!("{n:?}");
                if let Some((mantissa, exp)) = value.split_once('e') {
                    if let Ok(exp) = exp.parse::<i16>() {
                        return format!("{mantissa}e{exp:+03}");
                    }
                }
                value
            }
            Self::Boolean(true) => "True".into(),
            Self::Boolean(false) => "False".into(),
            Self::Text(s) => s,
            Self::None => "None".into(),
        }
    }

    fn as_float(&self) -> Result<f64, Error> {
        match self {
            Self::Integer(n) => {
                let converted = *n as f64;
                // In particular, integer true division must not round an operand
                // before dividing (e.g. 9007199254740993 / 3).
                if converted as i128 == i128::from(*n) {
                    Ok(converted)
                } else {
                    Err(Error::Limit)
                }
            }
            Self::Float(n) => Ok(*n),
            _ => Err(Error::Expression),
        }
    }

    fn binary(self, op: u8, rhs: Self) -> Result<Self, Error> {
        if let (Self::Integer(a), Self::Integer(b)) = (&self, &rhs) {
            if op != b'/' {
                return match op {
                    b'+' => a.checked_add(*b),
                    b'-' => a.checked_sub(*b),
                    b'*' => a.checked_mul(*b),
                    _ => return Err(Error::Expression),
                }
                .map(Self::Integer)
                .ok_or(Error::Limit);
            }
        }
        let (a, b) = (self.as_float()?, rhs.as_float()?);
        let n = match op {
            b'+' => a + b,
            b'-' => a - b,
            b'*' => a * b,
            b'/' if b == 0.0 => return Err(Error::DivisionByZero),
            b'/' => a / b,
            _ => return Err(Error::Expression),
        };
        n.is_finite().then_some(Self::Float(n)).ok_or(Error::Limit)
    }
}

#[derive(Debug, PartialEq)]
pub enum Evaluation {
    Print(String),
    Return(Value),
    Expression(Value),
}

impl Evaluation {
    pub fn captured(self) -> String {
        match self {
            Self::Print(text) => text,
            Self::Return(_) | Self::Expression(_) => "Success".into(),
        }
    }
}

pub fn capture(input: &str) -> Result<String, Error> {
    evaluate(input).map(Evaluation::captured)
}

/// Text for the Saved Messages calculator. A bare expression displays its value,
/// while the legacy Python APIs retain their separate return and stdout semantics.
pub fn calculate(input: &str) -> Result<String, Error> {
    let result = evaluate(input)?;
    if input.trim_matches(' ').is_empty() {
        return Err(Error::Expression);
    }
    Ok(match result {
        Evaluation::Print(text) => text.trim_end_matches('\n').to_owned(),
        Evaluation::Return(value) | Evaluation::Expression(value) => value.printed(),
    })
}

/// One statement. Bare expressions and explicit returns produce no captured stdout.
pub fn evaluate(input: &str) -> Result<Evaluation, Error> {
    let code = line(input, Error::Expression)?;
    if matches!(code, "" | "return") {
        return Ok(Evaluation::Return(Value::None));
    }
    if let Some(value) = code.strip_prefix("return ") {
        return Ok(Evaluation::Return(literal(value)?));
    }
    if let Some(args) = code.strip_prefix("print") {
        let value = args
            .trim_start_matches(' ')
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .ok_or(Error::Expression)?;
        let mut output = if value.trim_matches(' ').is_empty() {
            String::new()
        } else {
            literal(value)?.printed()
        };
        output.push('\n');
        return Ok(Evaluation::Print(output));
    }
    literal(code).map(Evaluation::Expression)
}

fn unquote(text: &str) -> Option<&str> {
    let quote = text.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    let inner = text.strip_prefix(quote)?.strip_suffix(quote)?;
    (!inner.contains([quote, '\\'])).then_some(inner)
}

fn literal(text: &str) -> Result<Value, Error> {
    let text = text.trim_matches(' ');
    match text {
        "None" => Ok(Value::None),
        "True" | "False" => Ok(Value::Boolean(text == "True")),
        _ if text.starts_with(['\'', '"']) => unquote(text)
            .map(|s| Value::Text(s.to_owned()))
            .ok_or(Error::Expression),
        _ => {
            let mut parser = Arithmetic { rest: text };
            let value = parser.expression(0, 0)?;
            if parser.rest.is_empty() {
                Ok(value)
            } else {
                Err(Error::Expression)
            }
        }
    }
}

struct Arithmetic<'a> {
    rest: &'a str,
}

impl Arithmetic<'_> {
    fn expression(&mut self, precedence: u8, depth: u8) -> Result<Value, Error> {
        let mut lhs = self.operand(depth)?;
        loop {
            self.rest = self.rest.trim_start_matches(' ');
            let Some(&op) = self.rest.as_bytes().first() else {
                break;
            };
            let priority = match op {
                b'+' | b'-' => 1,
                b'*' | b'/' => 2,
                _ => break,
            };
            if priority < precedence {
                break;
            }
            // Recurse only for tighter precedence; same-priority operators associate left.
            self.rest = &self.rest[1..];
            let rhs = self.expression(priority + 1, depth)?;
            lhs = lhs.binary(op, rhs)?;
        }
        Ok(lhs)
    }

    fn operand(&mut self, depth: u8) -> Result<Value, Error> {
        if depth >= MAX_DEPTH {
            return Err(Error::Limit);
        }
        self.rest = self.rest.trim_start_matches(' ');
        if let Some(rest) = self.rest.strip_prefix('(') {
            self.rest = rest;
            let value = self.expression(0, depth + 1)?;
            self.rest = self.rest.strip_prefix(')').ok_or(Error::Expression)?;
            return Ok(value);
        }
        if let Some(rest) = self.rest.strip_prefix('+') {
            self.rest = rest;
            return self.operand(depth + 1);
        }
        if let Some(rest) = self.rest.strip_prefix('-') {
            self.rest = rest;
            return match self.operand(depth + 1)? {
                Value::Integer(n) => n.checked_neg().map(Value::Integer).ok_or(Error::Limit),
                Value::Float(n) => Ok(Value::Float(-n)),
                _ => Err(Error::Expression),
            };
        }
        let n = self
            .rest
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b'.')
            .count();
        if n == 0 {
            return Err(Error::Expression);
        }
        let (number, rest) = self.rest.split_at(n);
        self.rest = rest;
        if number.contains('.') {
            let n = number.parse::<f64>().map_err(|_| Error::Expression)?;
            return n.is_finite().then_some(Value::Float(n)).ok_or(Error::Limit);
        }
        if number.starts_with('0') && number.bytes().any(|b| b != b'0') {
            return Err(Error::Expression);
        }
        number.parse().map(Value::Integer).map_err(|_| Error::Limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_echo_are_literal() {
        assert_eq!(
            shell("pagermaid --version").unwrap(),
            format!("RustMaid {}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(shell("echo hello   world").unwrap(), "hello world");
        assert_eq!(shell("echo '你好  世界'").unwrap(), "你好  世界");
        assert_eq!(shell("echo").unwrap(), "");
        for cmd in [
            "uname",
            "version extra",
            "echo -n ok",
            "echo $HOME",
            "echo %PATH%",
            "echo hi | sort",
            "echo hi; echo more",
            "echo x > result",
            "echo $(version)",
            "echo *",
            "echo hi\necho bye",
            "echo 'broken",
            "echo `date`",
        ] {
            assert_eq!(shell(cmd), Err(Error::Command), "{cmd:?}");
        }
        assert_eq!(shell(&" ".repeat(MAX_BYTES + 1)), Err(Error::Limit));
    }

    #[test]
    fn captures_stdout_and_preserves_explicit_return_types() {
        assert_eq!(capture("print((2 + 3) * -4)").unwrap(), "-20\n");
        assert_eq!(capture("print(18 / 3 / 2)").unwrap(), "3.0\n");
        assert_eq!(capture("print(1 / 100000)").unwrap(), "1e-05\n");
        assert_eq!(capture("print(10 - 2 * 3 - 1)").unwrap(), "3\n");
        assert_eq!(capture("print('hello')").unwrap(), "hello\n");
        assert_eq!(capture("print()").unwrap(), "\n");
        assert_eq!(capture("1 + 2").unwrap(), "Success");
        assert_eq!(calculate("1 + 2").unwrap(), "3");
        assert_eq!(calculate("print(1 + 2)").unwrap(), "3");
        assert_eq!(calculate("return 7 / 2").unwrap(), "3.5");
        assert_eq!(calculate(""), Err(Error::Expression));
        assert_eq!(capture("return True").unwrap(), "Success");
        for (src, value) in [
            ("return -(2 + 4) * 3", Value::Integer(-18)),
            ("return 7 / 2", Value::Float(3.5)),
            ("return '你好'", Value::Text("你好".into())),
            ("return False", Value::Boolean(false)),
            ("return None", Value::None),
        ] {
            assert_eq!(evaluate(src), Ok(Evaluation::Return(value)));
        }
    }

    #[test]
    fn rejects_other_syntax_and_bounds_before_producing_output() {
        for src in [
            "import sys",
            "return client",
            "return event.chat",
            "return vars()",
            "print('x'.upper())",
            "return open('file')",
            "return __import__('socket')",
            "print(1); print(2)",
            "print(1)\nprint(2)",
            "print(1) # comment",
            "return f'{client}'",
            "return 9 ** 999999",
            "return [2] * 9",
            "print(1, 2)",
            "return (1).__class__",
            "return 1 / / 2",
            "return 2+3 trailing",
            "return 'a' 'b'",
            "print((1 + 2)",
            "print(\0)",
        ] {
            assert_eq!(evaluate(src), Err(Error::Expression), "{src:?}");
        }
        assert_eq!(evaluate("print(1 / 0)"), Err(Error::DivisionByZero));
        assert_eq!(evaluate("return 9007199254740993 / 3"), Err(Error::Limit));
        assert_eq!(
            evaluate("return 9223372036854775807 + 1"),
            Err(Error::Limit)
        );
        assert_eq!(
            evaluate(&format!("{}1{}", "(".repeat(24), ")".repeat(24))),
            Err(Error::Limit)
        );
        assert_eq!(evaluate(&"9".repeat(MAX_BYTES + 1)), Err(Error::Limit));
    }
}
