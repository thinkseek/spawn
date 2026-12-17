//! `spawn ops relay <jev|model>`: executes embedded relay Python source via `python3 -I -`.

use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RelayKind {
    Jev,
    Model,
}

impl RelayKind {
    pub(super) fn parse(args: &[String]) -> Result<Self, String> {
        match args {
            [arg] if arg == "jev" => Ok(Self::Jev),
            [arg] if arg == "model" => Ok(Self::Model),
            _ => Err("usage: spawn ops relay <jev|model>".into()),
        }
    }

    pub(super) const fn script(self) -> &'static str {
        match self {
            Self::Jev => include_str!("../../../../scripts/jev-relay.py"),
            Self::Model => include_str!("../../../../scripts/model-relay.py"),
        }
    }
}

pub(super) fn run(args: &[String]) -> Result<i32, String> {
    let Ok(kind) = RelayKind::parse(args) else {
        eprintln!("usage: spawn ops relay <jev|model>");
        return Ok(2);
    };
    let mut cmd = Command::new("python3");
    let mut child = cmd
        .args(["-I", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(kind.script().as_bytes())
            .map_err(|e| e.to_string())?;
    }
    let st = child.wait().map_err(|e| e.to_string())?;
    Ok(st
        .code()
        .unwrap_or_else(|| st.signal().map_or(1, |s| 128 + s)))
}
