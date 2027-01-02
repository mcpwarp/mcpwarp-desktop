//! What a user pastes into the package form → registry, package, version,
//! arguments (docs/PHASE3.md §6, "Package"). Mirrors
//! `src/lib/packages.ts`; both run `tests/fixtures/package-input.json`.
//!
//! Accepts a bare name (`pkg`, `@scope/pkg`, `pkg@1.2.3`, `pkg==1.2.3`),
//! `npx`/`npm exec`/`pnpm dlx`/`yarn dlx`/`bunx`, `npm i -g`,
//! `uvx`/`uv tool run`, `pipx run`, `pip install`/`uv pip install`, any of
//! those behind Windows' `cmd /c`, and Claude-Desktop-style JSON
//! (`{"mcpServers": {name: {command, args, env}}}`, `servers`, the inner
//! object, or one entry). Custom registries, extra packages, another Python
//! and extras (`pkg[cli]`) are refused, not dropped: mcpwarp can't honour
//! them.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use crate::config::{Registry, exact_version, valid_package_name};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Parsed {
    /// `None` when the input doesn't say (a bare name): the form's toggle decides.
    pub registry: Option<Registry>,
    pub package: String,
    /// Only an exact version; a tag or a range means "resolve it".
    pub version: Option<String>,
    /// The program to run, when the snippet names one (`uvx --from pkg cmd`).
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// The server's name in a JSON snippet.
    pub name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParseErrorKind {
    Empty,
    Docker,
    /// A program (`node server.js`, a path), not a package.
    Command,
    /// A GitHub repository (`owner/repo`, its URL), not a package.
    Github,
    /// A custom registry, extra packages, another Python, extras.
    Unsupported,
    Unrecognized,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ParseError {
    pub kind: ParseErrorKind,
    pub message: String,
}

const EXTRAS: &str = "Packages with extras, like pkg[cli], aren't supported yet.";

impl ParseError {
    fn new(kind: ParseErrorKind) -> Self {
        let message = match kind {
            ParseErrorKind::Empty => "Paste a package name or the setup from its instructions.",
            ParseErrorKind::Docker => "Docker servers aren't supported yet.",
            ParseErrorKind::Command => {
                "That's a command, not a package. Use “Program on this computer” instead."
            }
            ParseErrorKind::Github => {
                "That looks like a GitHub repository. Paste the setup command from its README, or the package name from npm or PyPI."
            }
            ParseErrorKind::Unsupported => "Custom registries and extra packages aren't supported.",
            ParseErrorKind::Unrecognized => "mcpwarp couldn't find a package name in that.",
        };
        Self {
            kind,
            message: message.into(),
        }
    }
}

/// Splits on whitespace, keeping `"quoted parts"` and `'quoted parts'`
/// together, like `splitArgs` in `src/lib/command.ts`.
pub fn split_args(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has = false;
    for ch in line.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                has = true;
            }
            None if ch.is_whitespace() => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                has = false;
            }
            None => cur.push(ch),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn unrecognized() -> ParseError {
    ParseError::new(ParseErrorKind::Unrecognized)
}

fn unsupported() -> ParseError {
    ParseError::new(ParseErrorKind::Unsupported)
}

pub fn parse(input: &str) -> Result<Parsed, ParseError> {
    let s = input.trim();
    let s = s.strip_prefix("$ ").unwrap_or(s).trim();
    if s.is_empty() {
        return Err(ParseError::new(ParseErrorKind::Empty));
    }
    if s.starts_with('{') {
        return parse_json(s);
    }
    // Shell line continuations.
    let joined = s.replace("\\\r\n", " ").replace("\\\n", " ");
    parse_tokens(&split_args(&joined))
}

/// A JSON scalar as the argument or value a shell would pass: strings as
/// is, numbers and booleans spelled out; `null` only where `null_ok`.
fn scalar(v: &Value, null_ok: bool) -> Result<String, ParseError> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(number(n)),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Null if null_ok => Ok(String::new()),
        _ => Err(unrecognized()),
    }
}

/// A JSON number as JavaScript's `String(n)` spells it, so both parsers
/// agree: integers without a fraction (`3000.0` → `3000`, `-0.0` → `0`),
/// others as the shortest string that reads back the same (`1.5`).
/// (Beyond 1e21 or below 1e-6 JavaScript switches to exponents and the two
/// would differ; no server option looks like that.)
fn number(n: &serde_json::Number) -> String {
    match n.as_f64() {
        Some(f) if !n.is_i64() && !n.is_u64() && f.is_finite() => {
            if f == 0.0 {
                "0".into()
            } else if f.fract() == 0.0 && f.abs() < 1e21 {
                format!("{f:.0}")
            } else {
                f.to_string()
            }
        }
        _ => n.to_string(),
    }
}

fn parse_json(s: &str) -> Result<Parsed, ParseError> {
    let v: Value = serde_json::from_str(s).map_err(|_| unrecognized())?;
    let has_command = |v: &Value| v.get("command").is_some_and(Value::is_string);
    // Several servers: the first by name, whatever order the map keeps.
    let first_entry = |m: &Value| -> Option<(Option<String>, Value)> {
        m.as_object()?
            .iter()
            .filter(|(_, s)| has_command(s))
            .min_by(|a, b| a.0.cmp(b.0))
            .map(|(k, s)| (Some(k.clone()), s.clone()))
    };
    let (name, server) = if has_command(&v) {
        (None, v.clone())
    } else if let Some(e) = ["mcpServers", "servers"]
        .iter()
        .find_map(|k| v.get(*k).and_then(first_entry))
    {
        e
    } else {
        first_entry(&v).ok_or_else(unrecognized)?
    };
    let mut tokens = vec![server["command"].as_str().unwrap_or_default().to_owned()];
    match server.get("args") {
        None | Some(Value::Null) => {}
        Some(Value::Array(args)) => {
            for a in args {
                tokens.push(scalar(a, false)?);
            }
        }
        Some(_) => return Err(unrecognized()),
    }
    let mut p = parse_tokens(&tokens)?;
    p.name = name;
    match server.get("env") {
        None | Some(Value::Null) => {}
        Some(Value::Object(env)) => {
            for (k, v) in env {
                p.env.insert(k.clone(), scalar(v, true)?);
            }
        }
        Some(_) => return Err(unrecognized()),
    }
    Ok(p)
}

/// `npx.cmd`, `/usr/local/bin/npx` → `npx`.
fn program(t: &str) -> String {
    let base = t
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(t)
        .to_ascii_lowercase();
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".cmd"))
        .unwrap_or(&base)
        .to_owned()
}

fn looks_like_path(t: &str) -> bool {
    t.contains('/') || t.contains('\\') || t.starts_with('.') || t.starts_with('~')
}

const COMMANDS: [&str; 10] = [
    "node",
    "deno",
    "bun",
    "sh",
    "bash",
    "zsh",
    "cmd",
    "powershell",
    "java",
    "go",
];

const SCRIPT_EXTS: [&str; 9] = ["js", "mjs", "cjs", "ts", "py", "sh", "exe", "bat", "cmd"];

/// `bin/run`, `dist/server`: a path into a project, not `owner/repo`.
const DIRS: [&str; 10] = [
    "bin",
    "build",
    "dist",
    "lib",
    "node_modules",
    "out",
    "scripts",
    "src",
    "target",
    "venv",
];

fn segment(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `https://github.com/o/r…`, `github.com/o/r.git`.
fn github_url(t: &str) -> bool {
    let t = t.to_ascii_lowercase();
    let rest = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))
        .unwrap_or(&t);
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let Some(path) = rest.strip_prefix("github.com/") else {
        return false;
    };
    let Some((owner, rest)) = path.split_once('/') else {
        return false;
    };
    segment(owner) && rest.split(['/', '?', '#']).next().is_some_and(segment)
}

/// `owner/repo`, not `dir.d/x`, `a/b.py` or `bin/run`.
fn github_shorthand(t: &str) -> bool {
    let Some((owner, repo)) = t.split_once('/') else {
        return false;
    };
    let script = repo
        .rsplit_once('.')
        .is_some_and(|(_, ext)| SCRIPT_EXTS.contains(&ext.to_ascii_lowercase().as_str()));
    segment(owner)
        && segment(repo)
        && !owner.contains('.')
        && !DIRS.contains(&owner.to_ascii_lowercase().as_str())
        && !script
}

fn parse_tokens(t: &[String]) -> Result<Parsed, ParseError> {
    let Some(first) = t.first() else {
        return Err(ParseError::new(ParseErrorKind::Empty));
    };
    // `@scope/pkg` has a slash but isn't a path.
    if first.starts_with('@') {
        return bare(first, &t[1..]);
    }
    if github_url(first) {
        return Err(ParseError::new(ParseErrorKind::Github));
    }
    let prog = program(first);
    let rest = &t[1..];
    let sub = rest.first().map(String::as_str);
    match prog.as_str() {
        // Windows snippets: `cmd /c npx -y …`.
        "cmd"
            if sub
                .is_some_and(|s| s.eq_ignore_ascii_case("/c") || s.eq_ignore_ascii_case("/k")) =>
        {
            parse_tokens(&rest[1..])
        }
        "npx" | "bunx" => runner(Registry::Npm, rest),
        "npm" | "pnpm" | "yarn" => match sub {
            Some("exec" | "x" | "dlx") => runner(Registry::Npm, &rest[1..]),
            Some("install" | "i" | "add" | "isntall") => install(Registry::Npm, &rest[1..]),
            _ => Err(unrecognized()),
        },
        "uvx" => runner(Registry::Pypi, rest),
        "uv" => match (sub, rest.get(1).map(String::as_str)) {
            (Some("tool"), Some("run")) => runner(Registry::Pypi, &rest[2..]),
            (Some("tool" | "pip"), Some("install")) => install(Registry::Pypi, &rest[2..]),
            _ => Err(unrecognized()),
        },
        "pipx" => match sub {
            Some("run") => runner(Registry::Pypi, &rest[1..]),
            Some("install") => install(Registry::Pypi, &rest[1..]),
            _ => Err(unrecognized()),
        },
        "pip" | "pip3" => match sub {
            Some("install") => install(Registry::Pypi, &rest[1..]),
            _ => Err(unrecognized()),
        },
        "python" | "python3" | "py" => {
            let words: Vec<&str> = rest.iter().take(3).map(String::as_str).collect();
            if matches!(words.as_slice(), ["-m", "pip" | "pip3", "install"]) {
                install(Registry::Pypi, &rest[3..])
            } else {
                Err(ParseError::new(ParseErrorKind::Command))
            }
        }
        "docker" | "podman" => Err(ParseError::new(ParseErrorKind::Docker)),
        p if !COMMANDS.contains(&p) && github_shorthand(first) => {
            Err(ParseError::new(ParseErrorKind::Github))
        }
        p if COMMANDS.contains(&p) || looks_like_path(first) => {
            Err(ParseError::new(ParseErrorKind::Command))
        }
        _ => bare(first, rest),
    }
}

/// Flags mcpwarp can't honour: another registry, extra packages, another
/// Python (it runs uv's managed one). `-p` and `-w` mean `--python` and
/// `--with` only to the Python tools.
fn refused(registry: Registry, flag: &str) -> bool {
    matches!(
        flag,
        "--index-url"
            | "--extra-index-url"
            | "--default-index"
            | "--index"
            | "--registry"
            | "--with"
            | "--with-editable"
            | "--with-requirements"
            | "--python"
            | "-i"
    ) || (registry == Registry::Pypi && matches!(flag, "-p" | "-w"))
}

/// Runner flags that take a value and name the package.
fn names_package(registry: Registry, flag: &str) -> bool {
    matches!(flag, "--from" | "--package" | "--spec") || (registry == Registry::Npm && flag == "-p")
}

/// Install flags whose value isn't the package (`-r req.txt`, `--target dir`).
const INSTALL_VALUE_FLAGS: [&str; 13] = [
    "-r",
    "--requirement",
    "-c",
    "--constraint",
    "-e",
    "--editable",
    "--prefix",
    "-t",
    "--target",
    "--cache-dir",
    "--tag",
    "-w",
    "--workspace",
];

/// `--flag=value` → (`--flag`, Some(value)).
fn split_flag(tok: &str) -> (&str, Option<&str>) {
    match tok.split_once('=') {
        Some((f, v)) => (f, Some(v)),
        None => (tok, None),
    }
}

/// `npx [flags] <pkg> [args…]`, `uvx [--from <pkg>] <cmd> [args…]`, and
/// their relatives. Everything after the package (or the command) belongs
/// to the server; a `--` right after it is dropped.
fn runner(registry: Registry, rest: &[String]) -> Result<Parsed, ParseError> {
    let mut from: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let tok = rest[i].as_str();
        if tok == "--" {
            i += 1;
            break;
        }
        if !tok.starts_with('-') {
            break;
        }
        let (flag, inline) = split_flag(tok);
        if refused(registry, flag) {
            return Err(unsupported());
        }
        if names_package(registry, flag) {
            let value = match inline {
                Some(v) => v.to_owned(),
                None => {
                    i += 1;
                    rest.get(i).cloned().unwrap_or_default()
                }
            };
            from = Some(value);
        }
        i += 1;
    }
    let positional = rest.get(i).cloned();
    let (spec, command) = match from {
        Some(f) => (f, positional),
        None => (positional.ok_or_else(unrecognized)?, None),
    };
    let mut args = rest.get(i + 1..).unwrap_or_default();
    if args.first().is_some_and(|a| a == "--") {
        args = &args[1..];
    }
    let (package, version) = split_spec(registry, &spec)?;
    let package = checked(Some(registry), package)?;
    let command = command.filter(|c| base_matches(registry, &package, c));
    Ok(Parsed {
        registry: Some(registry),
        package,
        version,
        command,
        args: args.to_vec(),
        env: BTreeMap::new(),
        name: None,
    })
}

/// A named command is kept only when it isn't simply the package's own.
fn base_matches(registry: Registry, package: &str, command: &str) -> bool {
    match registry {
        Registry::Npm => package.rsplit('/').next() != Some(command),
        Registry::Pypi => super::normalize_pypi(package) != super::normalize_pypi(command),
    }
}

/// `npm i -g <pkg>`, `pip install <pkg>`: the first word that is neither a
/// flag nor a flag's value.
fn install(registry: Registry, rest: &[String]) -> Result<Parsed, ParseError> {
    let mut spec = None;
    let mut i = 0;
    while i < rest.len() {
        let tok = rest[i].as_str();
        if tok.starts_with('-') {
            let (flag, inline) = split_flag(tok);
            if refused(registry, flag) {
                return Err(unsupported());
            }
            if inline.is_none() && INSTALL_VALUE_FLAGS.contains(&flag) {
                i += 1;
            }
        } else {
            spec = Some(tok);
            break;
        }
        i += 1;
    }
    let (package, version) = split_spec(registry, spec.ok_or_else(unrecognized)?)?;
    Ok(Parsed {
        registry: Some(registry),
        package: checked(Some(registry), package)?,
        version,
        command: None,
        args: Vec::new(),
        env: BTreeMap::new(),
        name: None,
    })
}

/// A word on its own: `@scope/pkg` is npm, `pkg==1` PyPI, anything else
/// could be either. More words aren't a package.
fn bare(first: &str, rest: &[String]) -> Result<Parsed, ParseError> {
    if !rest.is_empty() {
        return Err(unrecognized());
    }
    let registry = if first.starts_with('@') {
        Some(Registry::Npm)
    } else if first.contains("==") || first.contains('[') {
        Some(Registry::Pypi)
    } else {
        None
    };
    let (package, version) = split_spec(registry.unwrap_or(Registry::Npm), first)?;
    Ok(Parsed {
        registry,
        package: checked(registry, package)?,
        version,
        command: None,
        args: Vec::new(),
        env: BTreeMap::new(),
        name: None,
    })
}

fn checked(registry: Option<Registry>, package: String) -> Result<String, ParseError> {
    let ok = match registry {
        Some(r) => valid_package_name(r, &package),
        None => {
            valid_package_name(Registry::Npm, &package)
                || valid_package_name(Registry::Pypi, &package)
        }
    };
    if ok { Ok(package) } else { Err(unrecognized()) }
}

/// `name@1.2.3` (npm; uvx too), `name==1.2.3`, `name>=1` (PyPI). Only an
/// exact version is kept; extras (`name[cli]`) are refused.
fn split_spec(registry: Registry, spec: &str) -> Result<(String, Option<String>), ParseError> {
    let exact = |v: &str| exact_version(registry, v).then(|| v.to_owned());
    if registry == Registry::Pypi {
        let name_end = spec
            .find(['[', '=', '<', '>', '~', '!', '@', ';', ' '])
            .unwrap_or(spec.len());
        let name = spec[..name_end].to_owned();
        let after = spec[name_end..].trim_start();
        if after.starts_with('[') {
            return Err(ParseError {
                kind: ParseErrorKind::Unsupported,
                message: EXTRAS.into(),
            });
        }
        let version = after
            .strip_prefix("==")
            .or_else(|| after.strip_prefix('@'))
            .and_then(|v| exact(v.trim()));
        return Ok((name, version));
    }
    Ok(match spec.rfind('@') {
        Some(at) if at > 0 => (spec[..at].to_owned(), exact(&spec[at + 1..])),
        _ => (spec.to_owned(), None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shared with `src/lib/packages.test.ts`, so both sides agree.
    #[test]
    fn matches_the_shared_fixture() {
        let raw = include_str!("../../../../../tests/fixtures/package-input.json");
        let cases: Vec<Value> = serde_json::from_str(raw).unwrap();
        assert!(cases.len() > 40);
        for c in cases {
            let input = c["input"].as_str().unwrap();
            let got = parse(input);
            if let Some(kind) = c.get("error") {
                let err = got.expect_err(input);
                assert_eq!(
                    serde_json::to_value(err.kind).unwrap(),
                    *kind,
                    "input {input:?}"
                );
                continue;
            }
            let p = got.unwrap_or_else(|e| panic!("input {input:?}: {e:?}"));
            let want = |k: &str| c.get(k).cloned().unwrap_or(Value::Null);
            assert_eq!(
                serde_json::to_value(p.registry).unwrap(),
                want("registry"),
                "registry of {input:?}"
            );
            assert_eq!(p.package, want("package"), "package of {input:?}");
            assert_eq!(
                serde_json::to_value(&p.version).unwrap(),
                want("version"),
                "version of {input:?}"
            );
            assert_eq!(
                serde_json::to_value(&p.command).unwrap(),
                want("command"),
                "command of {input:?}"
            );
            assert_eq!(
                serde_json::to_value(&p.args).unwrap(),
                c.get("args").cloned().unwrap_or(serde_json::json!([])),
                "args of {input:?}"
            );
            assert_eq!(
                serde_json::to_value(&p.env).unwrap(),
                c.get("env").cloned().unwrap_or(serde_json::json!({})),
                "env of {input:?}"
            );
            assert_eq!(
                serde_json::to_value(&p.name).unwrap(),
                want("name"),
                "name of {input:?}"
            );
        }
    }

    #[test]
    fn quotes_keep_spaces() {
        assert_eq!(
            split_args(r#"npx -y "my pkg" 'a b' x"#),
            ["npx", "-y", "my pkg", "a b", "x"]
        );
        assert_eq!(split_args(r#"node """#), ["node", ""]);
        assert!(split_args("   ").is_empty());
    }

    #[test]
    fn refusals_say_why() {
        assert_eq!(
            parse("uvx --index-url https://x mcp-server-fetch")
                .unwrap_err()
                .message,
            "Custom registries and extra packages aren't supported."
        );
        assert_eq!(parse("pip install x[cli]").unwrap_err().message, EXTRAS);
    }
}
