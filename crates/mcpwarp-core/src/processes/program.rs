//! A program that is already on this computer, as typed for a custom
//! command: `~` and `%NAME%` filled in, and what would keep it from
//! starting (docs/PHASE3.md §5, `program_check`).

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::expand_home;
use super::runtimes::{INHERITED_WINDOWS, Os, Runtimes, executable, is_file};

/// `s` with a leading `~` and, on Windows, `%NAME%` filled in from
/// `parent` (this process's environment). Only names in
/// [`INHERITED_WINDOWS`]: any other may hold a secret (a proxy's password)
/// and stays as typed, as cmd leaves a name it doesn't know.
pub fn expand(s: &str, parent: &[(String, String)]) -> String {
    expand_for(s, parent, Os::HOST)
}

fn expand_for(s: &str, parent: &[(String, String)], os: Os) -> String {
    let get = |name: &str| {
        parent
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    if os != Os::Windows {
        return expand_home(s, get("HOME"));
    }
    let mut out = String::new();
    let mut rest = s;
    while let Some((before, after)) = rest.split_once('%') {
        out.push_str(before);
        let known = after.split_once('%').and_then(|(name, tail)| {
            INHERITED_WINDOWS
                .iter()
                .any(|k| k.eq_ignore_ascii_case(name))
                .then(|| get(name))
                .flatten()
                .map(|v| (v, tail))
        });
        if let Some((value, tail)) = known {
            out.push_str(value);
            rest = tail;
        } else {
            out.push('%');
            rest = after;
        }
    }
    out.push_str(rest);
    expand_home(&out, get("USERPROFILE"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Missing<'a> {
    Folder(&'a Path),
    Program,
}

/// What is certainly not there, of the folder and a program given by its
/// full path. One that can't be read is left for the start to report. A
/// missing batch file must be caught here: its `cmd.exe` would start.
pub(super) fn missing<'a>(program: &str, folder: Option<&'a Path>, os: Os) -> Option<Missing<'a>> {
    let gone = |p: &Path| matches!(p.try_exists(), Ok(false));
    if let Some(f) = folder
        && gone(f)
    {
        return Some(Missing::Folder(f));
    }
    let path = Path::new(program);
    (path.is_absolute() && gone(path) && (os != Os::Windows || gone(&with_exe(program))))
        .then_some(Missing::Program)
}

pub(super) fn no_folder(folder: &Path) -> String {
    format!("Couldn't find the folder “{}”.", folder.display())
}

/// Windows tries a path with `.exe` added first.
fn with_exe(program: &str) -> PathBuf {
    format!("{program}.exe").into()
}

/// What will run, filled in, for the user to confirm. No `Debug`: the
/// arguments may hold secrets.
#[derive(Serialize)]
pub struct ProgramCheck {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    #[serde(flatten)]
    pub kind: ProgramKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProgramKind {
    /// A full path, and it is there.
    Path,
    /// A bare name, looked up at every start.
    LookedUp,
    /// A bare name that runs one of the bundled tools.
    BuiltIn { tool: String },
}

/// Checks a program before it is added; the error says what to fix.
pub fn check(
    command: &str,
    args: &[String],
    cwd: Option<&str>,
    runtimes: &Runtimes,
    parent: &[(String, String)],
) -> Result<ProgramCheck, String> {
    check_for(command, args, cwd, runtimes, parent, Os::HOST)
}

fn check_for(
    command: &str,
    args: &[String],
    cwd: Option<&str>,
    runtimes: &Runtimes,
    parent: &[(String, String)],
    os: Os,
) -> Result<ProgramCheck, String> {
    let windows = os == Os::Windows;
    let program = expand_for(command.trim(), parent, os);
    let args = args.iter().map(|a| expand_for(a, parent, os)).collect();
    let cwd = cwd
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| expand_for(c, parent, os));
    let folder = cwd.as_deref().map(Path::new);
    if folder.is_some_and(|f| !f.is_absolute()) {
        return Err(format!(
            "Use the full path to the folder it starts in, like {}.",
            example(windows)
        ));
    }
    match missing(&program, folder, os) {
        Some(Missing::Folder(f)) => return Err(no_folder(f)),
        Some(Missing::Program) => {
            return Err(format!(
                "Couldn't find “{program}”. Check the path, or click Choose to find it. If it has spaces, put quotes around it."
            ));
        }
        None => {}
    }
    if let Some(f) = folder.filter(|f| is_file(f)) {
        return Err(no_folder(f));
    }
    let bare = !program.contains('/') && !(windows && program.contains(['\\', ':']));
    let kind = if let Some(tool) = runtimes.built_in(&program, os) {
        ProgramKind::BuiltIn { tool }
    } else if bare {
        ProgramKind::LookedUp
    } else {
        check_path(&program, windows)?;
        ProgramKind::Path
    };
    Ok(ProgramCheck {
        program,
        args,
        cwd,
        kind,
    })
}

fn example(windows: bool) -> &'static str {
    if windows {
        r"C:\Users\you\server"
    } else {
        "/Users/you/server"
    }
}

fn check_path(program: &str, windows: bool) -> Result<(), String> {
    let path = Path::new(program);
    if !path.is_absolute() {
        return Err(format!(
            "Use the full path to the program, like {}.",
            example(windows)
        ));
    }
    if windows && is_file(&with_exe(program)) {
        return Ok(());
    }
    if path.is_dir() {
        return Err(format!(
            "“{program}” is a folder. Choose the program inside it."
        ));
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    let runner = match ext.as_str() {
        "js" | "mjs" | "cjs" => "node",
        _ => "python",
    };
    let script =
        format!("If it's a script, enter what runs it first, like: {runner} \"{program}\"");
    if windows && !matches!(ext.as_str(), "exe" | "com" | "bat" | "cmd") {
        return Err(format!(
            "Windows can't run “{file}” by itself. Choose a .exe, .com, .bat or .cmd file. {script}"
        ));
    }
    if !executable(path) {
        return Err(format!(
            "“{file}” isn't a program this computer can run. {script}"
        ));
    }
    Ok(())
}

/// The MCP server inside a macOS app: the one program in it with "mcp" in
/// its name. `None` when there is none, or several.
pub fn inside_app(app: &Path) -> Option<PathBuf> {
    let mut found = std::fs::read_dir(app.join("Contents/MacOS"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            let name = name.to_lowercase();
            name.contains("mcp")
                && !name.ends_with(".dylib")
                && !name.ends_with(".so")
                && executable(p)
        });
    let one = found.next()?;
    found.next().is_none().then_some(one)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Vec<(String, String)> {
        [
            ("HOME", "/Users/me"),
            ("USERPROFILE", r"C:\Users\Ann Lee"),
            ("LOCALAPPDATA", r"C:\Users\Ann Lee\AppData\Local"),
            ("SystemRoot", r"C:\Windows"),
            ("HTTP_PROXY", "http://me:hunter2@proxy"),
            ("PATH", "/secret/bin"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .to_vec()
    }

    #[test]
    fn windows_names_are_filled_in() {
        let on = |s: &str| expand_for(s, &env(), Os::Windows);
        for s in [
            r"%LOCALAPPDATA%\Roblox\mcp.bat",
            r"%LocalAppData%\Roblox\mcp.bat",
        ] {
            assert_eq!(on(s), r"C:\Users\Ann Lee\AppData\Local\Roblox\mcp.bat");
        }
        assert_eq!(
            on("%SystemRoot%;%USERPROFILE%"),
            r"C:\Windows;C:\Users\Ann Lee"
        );
        assert_eq!(on("100%SystemRoot%"), r"100C:\Windows");
        for s in [
            "100%",
            "a%20b%20c",
            "%NOPE%",
            "%%",
            "%HTTP_PROXY%",
            "%PATH%",
            // Listed, but not set here.
            "%APPDATA%",
        ] {
            assert_eq!(on(s), s);
        }
        assert_eq!(on("~"), r"C:\Users\Ann Lee");
    }

    #[test]
    fn elsewhere_only_the_home_folder_is() {
        for os in [Os::Mac, Os::Linux] {
            let on = |s: &str| expand_for(s, &env(), os);
            assert_eq!(on("~"), "/Users/me");
            assert_eq!(
                Path::new(&on("~/a b/server")),
                Path::new("/Users/me/a b/server")
            );
            for s in ["%LOCALAPPDATA%", "$HOME/x", "a~b", "--dir=~/x", "~bob/x"] {
                assert_eq!(on(s), s);
            }
        }
    }

    fn file(dir: &Path, name: &str, mode: u32) -> String {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = mode;
        p.to_string_lossy().into_owned()
    }

    fn checked(command: &str, cwd: Option<&str>, os: Os) -> Result<ProgramKind, String> {
        check_for(command, &[], cwd, &Runtimes::default(), &env(), os).map(|c| c.kind)
    }

    #[cfg(unix)]
    #[test]
    fn a_path_must_be_a_program() {
        let dir = tempfile::tempdir().unwrap();
        let on = |c: &str| checked(c, None, Os::Mac);
        assert_eq!(
            on(&file(dir.path(), "my server", 0o755)),
            Ok(ProgramKind::Path)
        );

        let gone = dir.path().join("gone").to_string_lossy().into_owned();
        assert_eq!(
            on(&gone).unwrap_err(),
            format!(
                "Couldn't find “{gone}”. Check the path, or click Choose to find it. If it has spaces, put quotes around it."
            )
        );
        let folder = dir.path().to_string_lossy().into_owned();
        assert_eq!(
            on(&folder).unwrap_err(),
            format!("“{folder}” is a folder. Choose the program inside it.")
        );
        let py = file(dir.path(), "server.py", 0o644);
        assert_eq!(
            on(&py).unwrap_err(),
            format!(
                "“server.py” isn't a program this computer can run. If it's a script, enter what runs it first, like: python \"{py}\""
            )
        );
        let js = file(dir.path(), "index.js", 0o644);
        assert!(
            on(&js)
                .unwrap_err()
                .ends_with(&format!("like: node \"{js}\""))
        );
        for relative in ["./server", "bin/server"] {
            assert_eq!(
                on(relative).unwrap_err(),
                "Use the full path to the program, like /Users/you/server."
            );
        }
    }

    #[test]
    fn windows_runs_only_some_file_types() {
        let dir = tempfile::tempdir().unwrap();
        let on = |c: &str| checked(c, None, Os::Windows);
        for name in ["a b.exe", "mcp.bat", "MCP.CMD"] {
            assert_eq!(on(&file(dir.path(), name, 0o755)), Ok(ProgramKind::Path));
        }
        let py = file(dir.path(), "server.py", 0o755);
        assert_eq!(
            on(&py).unwrap_err(),
            format!(
                "Windows can't run “server.py” by itself. Choose a .exe, .com, .bat or .cmd file. If it's a script, enter what runs it first, like: python \"{py}\""
            )
        );
        let tool = file(dir.path(), "tool.exe", 0o755);
        assert_eq!(
            on(tool.strip_suffix(".exe").unwrap()),
            Ok(ProgramKind::Path)
        );
        assert!(
            on(r".\mcp.bat")
                .unwrap_err()
                .starts_with("Use the full path to the program")
        );
        assert_eq!(on("cmd.exe"), Ok(ProgramKind::LookedUp));
    }

    #[test]
    fn the_folder_must_be_there() {
        let dir = tempfile::tempdir().unwrap();
        let on = |cwd: &str| checked("deno", Some(cwd), Os::HOST);
        assert_eq!(on(&dir.path().to_string_lossy()), Ok(ProgramKind::LookedUp));
        assert_eq!(on("  "), Ok(ProgramKind::LookedUp));
        let gone = dir.path().join("gone");
        assert_eq!(on(&gone.to_string_lossy()).unwrap_err(), no_folder(&gone));
        let f = file(dir.path(), "f", 0o644);
        assert_eq!(on(&f).unwrap_err(), no_folder(Path::new(&f)));
        assert!(
            on("servers/x")
                .unwrap_err()
                .starts_with("Use the full path to the folder")
        );
    }

    #[test]
    fn says_what_will_run() {
        use super::super::runtimes::{Node, Uv};
        let bundled = Runtimes {
            node: Some(Node {
                version: "1".into(),
                exe: "/b/node".into(),
                npm_cli: "/b/npm-cli.js".into(),
                npx_cli: "/b/npx-cli.js".into(),
            }),
            uv: Some(Uv {
                version: "1".into(),
                uv: "/b/uv".into(),
                uvx: "/b/uvx".into(),
            }),
        };
        let args = ["~/a b".to_owned(), "x".to_owned()];
        let on = |c: &str, os| check_for(c, &args, None, &bundled, &env(), os).ok();
        let npx = on(" npx ", Os::Mac).unwrap();
        assert_eq!(
            serde_json::to_value(&npx).unwrap(),
            serde_json::json!({
                "program": "npx",
                "args": [Path::new("/Users/me").join("a b").to_str(), "x"],
                "cwd": null, "kind": "built_in", "tool": "npx"
            })
        );
        let tool = |t: &str| ProgramKind::BuiltIn { tool: t.into() };
        assert_eq!(on("python", Os::Linux).unwrap().kind, tool("python"));
        assert_eq!(on("Python.EXE", Os::Windows).unwrap().kind, tool("python"));
        assert_eq!(on("deno", Os::Mac).unwrap().kind, ProgramKind::LookedUp);
        // Not bundled: the system's own.
        assert_eq!(checked("python", None, Os::Mac), Ok(ProgramKind::LookedUp));
    }

    #[cfg(unix)]
    #[test]
    fn an_apps_one_mcp_program_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Studio.app");
        let add = |name: &str, mode| file(&app, &format!("Contents/MacOS/{name}"), mode);
        assert_eq!(inside_app(&app), None);
        add("Studio", 0o755);
        add("libmcp.dylib", 0o755);
        add("mcp-notes.txt", 0o644);
        assert_eq!(inside_app(&app), None);
        let one = add("StudioMCP", 0o755);
        assert_eq!(inside_app(&app), Some(one.into()));
        add("other-mcp", 0o755);
        assert_eq!(inside_app(&app), None);
    }
}
