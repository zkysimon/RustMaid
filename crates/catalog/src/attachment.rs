//! A basic offline screen for Telegram Python files. This is a heuristic, not
//! a sandbox. Never import a plugin or resolve its dependencies to inspect it.
use anyhow::{bail, ensure, Result};
use rustpython_parser::{
    ast::{self, text_size::TextRange, Fold},
    lexer, Mode, Parse, Tok,
};

/// Keep the inspected bytes together so staging cannot reopen a different file.
pub struct CheckedAttachment(Vec<u8>);

impl CheckedAttachment {
    pub fn check(bytes: Vec<u8>) -> Result<Self> {
        ensure!(
            (1..=16 * 1024 * 1024).contains(&bytes.len()),
            "invalid file size"
        );
        let text = std::str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))?;
        // CPython honors encoding cookies. Refuse a different interpretation
        // of the bytes than the UTF-8 source inspected here.
        let coding = regex::Regex::new(r"(?m)^[ \t]*#.*?coding[:=][ \t]*([-\w.]+)")?;
        for line in text.lines().take(2) {
            if let Some(found) = coding.captures(line) {
                ensure!(
                    matches!(
                        found[1].to_ascii_lowercase().as_str(),
                        "utf-8" | "utf8" | "utf_8"
                    ),
                    "unsupported Python source encoding"
                );
            }
        }
        // Bound work before building and recursively walking the syntax tree.
        let mut line_tokens = 0;
        for (i, token) in lexer::lex(text, Mode::Module).enumerate() {
            let (token, _) = token.map_err(|_| anyhow::anyhow!("invalid Python token"))?;
            line_tokens = if matches!(token, Tok::Newline) {
                0
            } else {
                line_tokens + 1
            };
            ensure!(
                i < 65_536 && line_tokens <= 512,
                "Python inspection budget exceeded"
            );
        }
        let body = ast::Suite::parse(text, "<attachment>")
            .map_err(|_| anyhow::anyhow!("invalid Python syntax"))?;
        for statement in body {
            Screen.fold_stmt(statement)?;
        }
        Ok(Self(bytes))
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    pub(super) fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

struct Screen;

fn check_reference(name: &str) -> Result<()> {
    match name {
        "eval" | "exec" | "__import__" | "__builtins__" | "import_module" | "exec_module" => {
            bail!("dynamic code execution")
        }
        "system"
        | "popen"
        | "Popen"
        | "create_subprocess_exec"
        | "create_subprocess_shell"
        | "execv"
        | "execve"
        | "spawnv"
        | "startfile" => bail!("external command execution"),
        "export_session_string" | "StringSession" | "auth_key" => bail!("Telegram session access"),
        "rmtree" => bail!("recursive deletion"),
        _ => Ok(()),
    }
}

fn check_module(name: &str) -> Result<()> {
    match name.split('.').next() {
        Some("subprocess" | "ctypes" | "marshal" | "pickle") => bail!("high-risk Python module"),
        _ => Ok(()),
    }
}

// Fold also visits argument defaults, keyword values, comprehensions and
// formatted strings. String literals and comments containing code are inert.
impl Fold<TextRange> for Screen {
    type TargetU = TextRange;
    type Error = anyhow::Error;
    type UserContext = ();

    fn will_map_user(&mut self, _: &TextRange) {}

    fn map_user(&mut self, range: TextRange, _: ()) -> Result<TextRange> {
        Ok(range)
    }

    fn fold_stmt(&mut self, node: ast::Stmt) -> Result<ast::Stmt> {
        match &node {
            ast::Stmt::Import(import) => {
                for alias in &import.names {
                    check_module(alias.name.as_str())?;
                }
            }
            ast::Stmt::ImportFrom(import) => {
                if let Some(module) = &import.module {
                    check_module(module.as_str())?;
                }
                for alias in &import.names {
                    check_reference(alias.name.as_str())?;
                }
            }
            _ => (),
        }
        ast::fold::fold_stmt(self, node)
    }

    fn fold_expr(&mut self, node: ast::Expr) -> Result<ast::Expr> {
        match &node {
            ast::Expr::Name(name) if name.id.as_str() == "compile" => {
                bail!("dynamic code compilation")
            }
            ast::Expr::Name(name) => check_reference(name.id.as_str())?,
            // platform.system() takes no arguments and only identifies the OS.
            ast::Expr::Call(call) if call.args.is_empty() && call.keywords.is_empty() => {
                if let ast::Expr::Attribute(attr) = call.func.as_ref() {
                    if attr.attr.as_str() == "system"
                        && matches!(attr.value.as_ref(), ast::Expr::Name(n) if n.id.as_str() == "platform")
                    {
                        return Ok(node);
                    }
                }
            }
            ast::Expr::Attribute(attr) => check_reference(attr.attr.as_str())?,
            ast::Expr::Constant(value) => {
                if let ast::Constant::Str(path) = &value.value {
                    ensure!(
                        !path.ends_with(".session") && !path.ends_with(".session-journal"),
                        "Telegram session file access"
                    );
                }
            }
            _ => (),
        }
        ast::fold::fold_expr(self, node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_checks_code_without_executing_it() {
        for source in [
            "exec(payload)",
            "async def f():\n    await client.export_session_string()",
            "from os import system as run\nrun(command)",
            "import subprocess as proc",
            "import os as platform_os\nplatform_os.system(command)",
            "import os as platform\nplatform.system(command)",
            "def f(value=eval(data)): pass",
            "send(text=f'{eval(data)}')",
            "open('account.session', 'rb')",
            "# coding: utf-7\npass",
            "def bad(:",
        ] {
            assert!(
                CheckedAttachment::check(source.as_bytes().to_vec()).is_err(),
                "{source}"
            );
        }
        let clean = b"\xef\xbb\xbf# coding: utf-8\n# os.system(cmd)\ntext = 'exec(cmd)'\nfrom pyrogram import filters\nplatform.system()\n";
        assert_eq!(
            CheckedAttachment::check(clean.to_vec()).unwrap().bytes(),
            clean
        );
        assert!(CheckedAttachment::check(vec![0xff]).is_err());
    }
}
