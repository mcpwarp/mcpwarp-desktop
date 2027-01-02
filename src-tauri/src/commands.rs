//! UI → Rust commands (the "Core <-> UI contract" in docs/ARCHITECTURE.md).
//! Every command returns a user-readable error string. Commands that change
//! state hold [`AppState::guard`] for their whole run.

use std::collections::BTreeMap;
use std::sync::Arc;

use mcpwarp_core::auth::AuthStatus;
use mcpwarp_core::config::{
    McpVersionSetting, Registry, ServerConfig, Target, Transport, exact_version, valid_env_name,
    valid_http_path, valid_package_name,
};
use mcpwarp_core::engine::{EngineError, ServerView, TunnelState};
use mcpwarp_core::logs::LogLine;
use mcpwarp_core::probe::{self, Discovery, ProbeResult};
use mcpwarp_core::processes::packages::input::{self, Parsed};
use mcpwarp_core::processes::packages::{NO_RUNTIME, registry};
use mcpwarp_core::processes::program::{self, ProgramCheck};
use mcpwarp_core::processes::runtimes::parent_env;
use mcpwarp_core::processes::{Lookup, PackageTestResult, SecretStore, Suggestion, TestSpec};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use crate::errors;
use crate::events::FlowOutcome;
use crate::normalize;
use crate::runtimes::RuntimesStatus;
use crate::state::{
    AppSnapshot, AppState, Features, KeepAwakeView, SettingsView, UrlEdit, emit_flow,
};
use crate::tray::PresenceView;
use crate::update::UpdateView;

type Res<T> = Result<T, String>;

#[derive(Clone, Debug, Serialize)]
pub struct DeviceFlowView {
    pub verification_url: String,
    pub user_code: String,
    /// Seconds.
    pub expires_in: u64,
}

/// What `server_add` accepts. The URL may be anything `normalize::local_url`
/// understands (a port, `host:port`, a full URL). A custom command's or a
/// package's env values go to the keychain, their names to the config.
#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TargetInput {
    Http {
        url: String,
    },
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        transport: Transport,
    },
    /// `version` left out (or a tag) is resolved to the latest exact one
    /// before saving.
    Package(PackageInput),
}

/// A package as the form describes it: `server_add`'s package target and
/// `package_test`'s spec.
#[derive(Clone, Deserialize)]
pub struct PackageInput {
    pub registry: Registry,
    pub package: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Stdio (the default) or a web server on a port (docs/PHASE3.md §10).
    #[serde(default)]
    pub transport: Transport,
    /// `package_test` only: a port the last test saw it announce.
    #[serde(default)]
    pub port_hint: Option<u16>,
}

impl std::fmt::Debug for PackageInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Package")
            .field("registry", &self.registry)
            .field("package", &self.package)
            .field("version", &self.version)
            .field("command", &self.command)
            .field("args", &self.args.len())
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("cwd", &self.cwd)
            .field("transport", &self.transport)
            .finish()
    }
}

/// Env values and arguments may hold secrets: only names and counts show.
impl std::fmt::Debug for TargetInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http { url } => f.debug_struct("Http").field("url", url).finish(),
            Self::Stdio {
                command,
                args,
                env,
                cwd,
                transport,
            } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", &args.len())
                .field("env", &env.keys().collect::<Vec<_>>())
                .field("cwd", cwd)
                .field("transport", transport)
                .finish(),
            Self::Package(p) => p.fmt(f),
        }
    }
}

fn env_values(env: BTreeMap<String, String>) -> Res<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for (k, v) in env {
        let k = k.trim().to_owned();
        if !valid_env_name(&k) {
            return Err(bad_env_name(&k));
        }
        values.insert(k, v);
    }
    Ok(values)
}

fn working_folder(cwd: Option<&str>) -> Res<Option<std::path::PathBuf>> {
    match cwd.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) if std::path::Path::new(c).is_absolute() => Ok(Some(c.into())),
        Some(_) => Err("The working folder must be a full path.".into()),
        None => Ok(None),
    }
}

/// A custom command's: a full path once filled in, saved as typed.
fn program_folder(cwd: Option<String>) -> Res<Option<std::path::PathBuf>> {
    let typed = trimmed(cwd);
    let full = typed.as_deref().map(|c| program::expand(c, &parent_env()));
    working_folder(full.as_deref())?;
    Ok(typed.map(Into::into))
}

fn trimmed(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// A web server's port and path as the form sent them: an empty path is
/// "find it", a port must be 1–65535 and a path start with `/`.
fn checked_transport(t: Transport) -> Res<Transport> {
    match t {
        Transport::Stdio => Ok(Transport::Stdio),
        Transport::Http { port, path } => {
            if port == Some(0) {
                return Err("The port must be a number from 1 to 65535.".into());
            }
            let path = trimmed(path);
            if let Some(p) = &path
                && !valid_http_path(p)
            {
                return Err("The path must start with / and have no spaces, like /mcp.".into());
            }
            Ok(Transport::Http { port, path })
        }
    }
}

impl PackageInput {
    fn checked_package(&self) -> Res<String> {
        let package = self.package.trim().to_owned();
        if package.is_empty() {
            return Err("Enter the package name.".into());
        }
        if !valid_package_name(self.registry, &package) {
            return Err(format!(
                "“{package}” isn't a {} package name.",
                registry_label(self.registry)
            ));
        }
        Ok(package)
    }

    /// The test step's spec.
    fn into_test_spec(self) -> Res<TestSpec> {
        Ok(TestSpec {
            registry: Some(self.registry),
            package: self.checked_package()?,
            version: trimmed(self.version),
            command: trimmed(self.command),
            env: env_values(self.env)?,
            cwd: working_folder(self.cwd.as_deref())?,
            args: self.args,
            transport: checked_transport(self.transport)?,
            port_hint: self.port_hint.filter(|p| *p != 0),
        })
    }

    /// The target to save (with `version` resolved by the caller) and the
    /// env values for the keychain.
    fn into_target(self, version: String) -> Res<(Target, BTreeMap<String, String>)> {
        let package = self.checked_package()?;
        let values = env_values(self.env)?;
        let cwd = working_folder(self.cwd.as_deref())?;
        Ok((
            Target::Package {
                registry: self.registry,
                package,
                version,
                command: trimmed(self.command),
                args: self.args,
                env_keys: values.keys().cloned().collect(),
                cwd,
                transport: checked_transport(self.transport)?,
                mcp_version: McpVersionSetting::Auto,
            },
            values,
        ))
    }
}

fn registry_label(r: Registry) -> &'static str {
    match r {
        Registry::Npm => "npm",
        Registry::Pypi => "PyPI",
    }
}

/// The exact version to save: the one asked for if it's exact, else the
/// registry's latest (`latest(registry, package)` asks it). Returns the
/// registry's spelling of the name too.
async fn resolve_version<F, Fut>(p: &PackageInput, latest: F) -> Res<(String, String)>
where
    F: FnOnce(Registry, String) -> Fut,
    Fut: std::future::Future<Output = Lookup>,
{
    let package = p.checked_package()?;
    if let Some(v) = p.version.as_deref().map(str::trim)
        && exact_version(p.registry, v)
    {
        return Ok((package, v.to_owned()));
    }
    match latest(p.registry, package).await {
        Lookup::Found(f) => Ok((f.package, f.version)),
        Lookup::Missing(m) => Err(m.detail),
    }
}

/// Deletes a removed server's env values. Every target but a plain URL may
/// have some, including one from a newer app (`Unknown`). Returns whether
/// it looked.
pub(crate) async fn forget_env(
    secrets: Arc<dyn SecretStore>,
    name: &str,
    target: &Target,
) -> Res<bool> {
    if matches!(target, Target::Http { .. }) {
        return Ok(false);
    }
    let name = name.to_owned();
    tauri::async_runtime::spawn_blocking(move || secrets.save_env(&name, &BTreeMap::new()))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| errors::secrets(&e))?;
    Ok(true)
}

fn bad_env_name(name: &str) -> String {
    format!("“{name}” can't be used as a setting name. Use letters, numbers and _.")
}

impl TargetInput {
    /// The target to save and the env values for the keychain.
    pub fn into_target(self) -> Res<(Target, BTreeMap<String, String>)> {
        match self {
            Self::Http { url } => Ok((
                Target::Http {
                    url: normalize::local_url(&url)?,
                },
                BTreeMap::new(),
            )),
            Self::Stdio {
                command,
                args,
                env,
                cwd,
                transport,
            } => {
                let command = command.trim().to_owned();
                if command.is_empty() {
                    return Err("Enter the command to run.".into());
                }
                let values = env_values(env)?;
                let cwd = program_folder(cwd)?;
                Ok((
                    Target::Stdio {
                        command,
                        args,
                        env_keys: values.keys().cloned().collect(),
                        cwd,
                        transport: checked_transport(transport)?,
                        mcp_version: McpVersionSetting::Auto,
                    },
                    values,
                ))
            }
            Self::Package(p) => {
                let version = trimmed(p.version.clone())
                    .filter(|v| exact_version(p.registry, v))
                    .ok_or("Choose a version first.")?;
                p.into_target(version)
            }
        }
    }
}

#[tauri::command]
pub async fn auth_status(app: AppHandle, state: State<'_, AppState>) -> Res<AuthStatus> {
    let _guard = state.guard().await;
    state.load_auth(&app).await.map_err(|e| {
        tracing::warn!(error = %e, "auth status");
        errors::auth(&e)
    })
}

#[tauri::command]
pub async fn auth_begin_device_flow(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Res<DeviceFlowView> {
    // Only while starting: a restart cancels the polling task anyway.
    let _guard = state.guard().await;
    state.cancel_device_flow();
    let rt = state.rt();
    let flow = rt.auth.begin_device_flow().await.map_err(|e| {
        tracing::warn!(error = %e, "could not start the device flow");
        errors::auth(&e)
    })?;
    let view = DeviceFlowView {
        verification_url: flow.verification_url().to_owned(),
        user_code: flow.user_code.clone(),
        expires_in: flow.expires_in.as_secs(),
    };
    let task = tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        let outcome = match rt.auth.complete_device_flow(flow).await {
            Ok(_) => {
                tracing::info!("signed in with the browser");
                app.state::<AppState>().start_after_sign_in().await;
                FlowOutcome::SignedIn
            }
            Err(e) => {
                tracing::warn!(error = %e, "device flow ended without signing in");
                FlowOutcome::from_error(&e)
            }
        };
        emit_flow(&app, rt.auth.status(), outcome);
    });
    state.set_device_flow(task);
    Ok(view)
}

#[tauri::command]
pub async fn auth_cancel(app: AppHandle, state: State<'_, AppState>) -> Res<()> {
    let _guard = state.guard().await;
    if state.cancel_device_flow() {
        emit_flow(&app, state.rt().auth.status(), FlowOutcome::Cancelled);
    }
    Ok(())
}

#[tauri::command]
pub async fn auth_use_pat(state: State<'_, AppState>, token: String) -> Res<AuthStatus> {
    let _guard = state.guard().await;
    state.cancel_device_flow();
    let status = state.rt().auth.use_pat(&token).await.map_err(|e| {
        // The error never contains the token.
        tracing::warn!(error = %e, "access token rejected");
        errors::auth(&e)
    })?;
    state.start_after_sign_in().await;
    Ok(status)
}

/// Closes the tunnel, forgets the credentials, then stops the servers'
/// processes (their servers stay enabled). If forgetting fails while still
/// signed in, the tunnel comes back and the processes are left as they were.
#[tauri::command]
pub async fn auth_logout(state: State<'_, AppState>) -> Res<()> {
    let _guard = state.guard().await;
    state.cancel_device_flow();
    let rt = state.rt();
    let _ = rt.engine.stop().await;
    if let Err(e) = rt.auth.logout().await {
        tracing::error!(error = %e, "sign-out failed");
        if matches!(rt.auth.status(), AuthStatus::SignedIn { .. }) {
            let _ = rt.engine.start().await;
        }
        return Err(errors::auth(&e));
    }
    state.follow_sign_out(&rt.auth, &rt.engine).await;
    Ok(())
}

#[tauri::command]
pub fn servers_list(state: State<'_, AppState>) -> Vec<ServerView> {
    state.rt().engine.list()
}

/// Auth, tunnel and servers in one consistent read, plus startup notices.
/// The UI rebuilds from this.
#[tauri::command]
pub async fn snapshot(app: AppHandle, state: State<'_, AppState>) -> Res<AppSnapshot> {
    Ok(state.snapshot(&app).await)
}

/// If saving fails after the engine changed, the change is undone so the
/// app and `config.json` agree. Env values are written to the keychain
/// first and deleted again if the add doesn't stick.
#[tauri::command]
pub async fn server_add(state: State<'_, AppState>, name: String, target: TargetInput) -> Res<()> {
    // Resolved before taking any lock: it may ask the registry.
    let target = match target {
        TargetInput::Package(mut p) => {
            if !state.features().runtimes {
                return Err(NO_RUNTIME.into());
            }
            let pm = state.processes();
            let (package, version) = resolve_version(&p, |registry, package| async move {
                pm.lookup(registry, &package, None).await
            })
            .await?;
            p.package = package;
            p.version = Some(version);
            TargetInput::Package(p)
        }
        t => t,
    };
    let _guard = state.guard().await;
    let _servers = state.servers_lock().await;
    let (target, env) = target.into_target()?;
    let cfg = ServerConfig {
        name: name.trim().to_owned(),
        target,
        enabled: true,
    };
    let name = cfg.name.clone();
    let engine = state.rt().engine.clone();
    cfg.validate()
        .map_err(|e| errors::engine(EngineError::InvalidConfig(e)))?;
    // A keychain item under this name belongs to the existing server.
    if engine.list().iter().any(|s| s.name == name) {
        return Err(errors::engine(EngineError::Duplicate(name)));
    }
    if !env.is_empty() {
        state.save_env(&name, &env).await?;
    }
    let undo_env = || async {
        if !env.is_empty()
            && let Err(e) = state.save_env(&name, &BTreeMap::new()).await
        {
            tracing::error!(error = %e, name, "could not delete the settings of an unsaved add");
        }
    };
    if let Err(e) = engine.add(cfg).await {
        // A duplicate's keychain item is the existing server's: keep it.
        if !matches!(e, EngineError::Duplicate(_)) {
            undo_env().await;
        }
        return Err(errors::engine(e));
    }
    if let Err(e) = state.persist_servers().await {
        if let Err(re) = engine.remove(&name).await {
            tracing::error!(error = %re, name, "could not undo an unsaved add");
        }
        undo_env().await;
        return Err(format!("{e} “{name}” was not added."));
    }
    Ok(())
}

#[tauri::command]
pub async fn server_remove(state: State<'_, AppState>, name: String) -> Res<()> {
    let _guard = state.guard().await;
    let _servers = state.servers_lock().await;
    let engine = state.rt().engine.clone();
    let before = engine
        .list()
        .into_iter()
        .find(|s| s.name == name)
        .map(|s| s.config());
    engine.remove(&name).await.map_err(errors::engine)?;
    if let Err(e) = state.persist_servers().await {
        if let Some(cfg) = before
            && let Err(re) = engine.add(cfg).await
        {
            tracing::error!(error = %re, name, "could not undo an unsaved remove");
        }
        return Err(format!("{e} “{name}” was kept."));
    }
    // Config first, then the keychain.
    if let Some(cfg) = &before
        && let Err(e) = forget_env(state.processes().secrets().clone(), &name, &cfg.target).await
    {
        tracing::warn!(error = %e, name, "could not delete a removed server's settings");
    }
    // The last server using a package takes its install along.
    if before.is_some_and(|c| matches!(c.target, Target::Package { .. })) {
        state.collect_installs();
    }
    Ok(())
}

/// What a custom command would run, filled in, for the user to confirm
/// before `server_add`. The error says what to fix.
#[tauri::command]
pub async fn program_check(
    state: State<'_, AppState>,
    command: String,
    args: Vec<String>,
    cwd: Option<String>,
) -> Res<ProgramCheck> {
    program::check(
        &command,
        &args,
        cwd.as_deref(),
        state.runtimes(),
        &parent_env(),
    )
}

/// What `program_pick` returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Picked {
    Path(String),
    /// A macOS app (by name) without one clear MCP server inside.
    App(String),
}

/// The system's file picker; `null` when it was cancelled.
#[tauri::command]
pub async fn program_pick(app: AppHandle, window: tauri::WebviewWindow) -> Res<Option<Picked>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let dialog = app.dialog().file().set_parent(&window);
    // Elsewhere programs have no extension, and a filter greys them out.
    #[cfg(windows)]
    let dialog = dialog.add_filter("Programs", &["exe", "com", "bat", "cmd"]);
    dialog.pick_file(move |f| {
        let _ = tx.send(f);
    });
    let Some(file) = rx.await.ok().flatten() else {
        return Ok(None);
    };
    Ok(Some(picked(file.into_path().map_err(|e| e.to_string())?)))
}

/// The macOS picker can't look inside an app: it returns the app itself.
fn picked(path: std::path::PathBuf) -> Picked {
    let lossy = |p: &std::path::Path| p.to_string_lossy().into_owned();
    if !(path.is_dir() && path.extension().is_some_and(|e| e == "app")) {
        return Picked::Path(lossy(&path));
    }
    match program::inside_app(&path) {
        Some(p) => Picked::Path(lossy(&p)),
        None => Picked::App(lossy(path.file_stem().unwrap_or_default().as_ref())),
    }
}

/// What `package_lookup` returns: the registry's answer and what was read
/// from the input (`null` when it couldn't be read).
#[derive(Clone, Debug, Serialize)]
pub struct LookupView {
    #[serde(flatten)]
    pub lookup: Lookup,
    pub parsed: Option<Parsed>,
}

/// `input` is what the user typed or pasted: a name, `name@version`, a
/// command line or a JSON snippet. `registry` is the form's toggle; what
/// the input itself says (`npx`, `uvx`, a scope) wins over it.
#[tauri::command]
pub async fn package_lookup(
    state: State<'_, AppState>,
    registry: Option<Registry>,
    input: String,
) -> Res<LookupView> {
    let parsed = match input::parse(&input) {
        Ok(p) => p,
        Err(e) => {
            return Ok(LookupView {
                lookup: Lookup::Missing(registry::Missing {
                    found: false,
                    reason: registry::MissReason::Invalid,
                    detail: e.message,
                }),
                parsed: None,
            });
        }
    };
    let reg = parsed.registry.or(registry).unwrap_or(Registry::Npm);
    let lookup = state
        .processes()
        .lookup(reg, &parsed.package, parsed.version.as_deref())
        .await;
    Ok(LookupView {
        lookup,
        parsed: Some(parsed),
    })
}

/// Autocomplete for the Package field: npm's search for `text`, at most
/// eight, MCP packages first. Always empty for PyPI (no public search) and
/// when npm can't be reached.
#[tauri::command]
pub async fn package_suggest(
    state: State<'_, AppState>,
    registry: Registry,
    text: String,
) -> Res<Vec<Suggestion>> {
    Ok(state.processes().suggest(registry, &text).await)
}

/// Installs (or reuses) the package, starts it once and lists its tools.
/// `test_id` is minted by the UI; progress comes as `package:progress`
/// with it. One test at a time: a new one cancels the one running.
#[tauri::command]
pub async fn package_test(
    state: State<'_, AppState>,
    test_id: String,
    spec: PackageInput,
) -> Res<PackageTestResult> {
    // First, so a cancel sent while the checks below run isn't lost; the
    // guard ends the test however this returns.
    let guard = state.processes().begin_test(&test_id);
    if !state.features().runtimes {
        return Err(NO_RUNTIME.into());
    }
    let spec = spec.into_test_spec()?;
    Ok(state
        .processes()
        .test_package(&test_id, spec, guard.cancel_signal())
        .await)
}

/// Stops a running test; its result comes back `cancelled`. An id that
/// isn't the running test does nothing.
#[tauri::command]
pub fn package_test_cancel(state: State<'_, AppState>, test_id: String) {
    state.processes().cancel_test(&test_id);
}

/// Restarts a server's process now and clears "Keeps stopping". A no-op
/// for servers without one.
#[tauri::command]
pub async fn server_restart(state: State<'_, AppState>, name: String) -> Res<()> {
    let _guard = state.guard().await;
    if !state.rt().engine.list().iter().any(|s| s.name == name) {
        return Err(errors::engine(EngineError::NotFound(name)));
    }
    state.processes().restart(&name);
    Ok(())
}

/// The Settings sheet's Save. Upserts env values (`null` deletes one):
/// values to the keychain, names to the config. `transport`, when given,
/// sets how it talks MCP: over stdio, or as a web server on a port
/// (docs/PHASE3.md §10); `mcp_version`, when given, who decides the MCP
/// version a stdio child is served as. Anything changed restarts the
/// process once if it runs. Values never come back to the UI. Undone if
/// saving the config fails.
#[tauri::command]
pub async fn server_set_env(
    state: State<'_, AppState>,
    name: String,
    env: BTreeMap<String, Option<String>>,
    renames: Option<BTreeMap<String, String>>,
    transport: Option<Transport>,
    mcp_version: Option<McpVersionSetting>,
) -> Res<()> {
    let _guard = state.guard().await;
    let _servers = state.servers_lock().await;
    let engine = state.rt().engine.clone();
    let server = engine
        .list()
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| errors::engine(EngineError::NotFound(name.clone())))?;
    if !server.target.is_process() {
        return Err("Only servers that run on this computer have settings.".into());
    }
    let old_keys = server.target.env_keys().to_vec();
    let old = state.load_env(&name).await?;
    let current: BTreeMap<String, String> = old
        .iter()
        .filter(|(k, _)| old_keys.contains(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut next = apply_renames(&current, renames.unwrap_or_default())?;
    for (k, v) in env {
        let k = k.trim().to_owned();
        if !valid_env_name(&k) {
            return Err(bad_env_name(&k));
        }
        match v {
            Some(v) => next.insert(k, v),
            None => next.remove(&k),
        };
    }
    let keys: Vec<String> = next.keys().cloned().collect();
    let mut sorted_old = old_keys.clone();
    sorted_old.sort();
    let env_changed = !(next == current && keys == sorted_old);
    let old_transport = server.target.transport().cloned();
    let transport = transport
        .map(checked_transport)
        .transpose()?
        .filter(|t| Some(t) != old_transport.as_ref());
    let old_mcp_version = server.target.mcp_version();
    let mcp_version = mcp_version.filter(|v| Some(*v) != old_mcp_version);
    if !env_changed && transport.is_none() && mcp_version.is_none() {
        // Nothing changed: no write, no restart.
        return Ok(());
    }
    if env_changed {
        state.save_env(&name, &next).await?;
    }
    let restore = || async {
        if env_changed && let Err(e) = state.save_env(&name, &old).await {
            tracing::error!(error = %e, name, "could not restore a server's settings");
        }
    };
    let changed = match engine
        .set_run(
            &name,
            env_changed.then_some(keys),
            transport.clone(),
            mcp_version,
        )
        .await
    {
        Ok(c) => c,
        Err(e) => {
            restore().await;
            return Err(errors::engine(e));
        }
    };
    if let Err(e) = state.persist_servers().await {
        if changed
            && let Err(re) = engine
                .set_run(
                    &name,
                    Some(old_keys),
                    transport.and(old_transport),
                    mcp_version.and(old_mcp_version),
                )
                .await
        {
            tracing::error!(error = %re, name, "could not undo unsaved settings");
        }
        restore().await;
        return Err(format!("{e} “{name}” keeps its old settings."));
    }
    // New names, a new mode or a new MCP version setting already gave it a
    // new process; new values alone need a restart.
    if !changed {
        state.processes().restart(&name);
    }
    Ok(())
}

/// Moves saved values to new names (`{old: new}`): the UI never has the
/// values, so a rename can't be sent as a delete plus a set.
fn apply_renames(
    current: &BTreeMap<String, String>,
    renames: BTreeMap<String, String>,
) -> Res<BTreeMap<String, String>> {
    let mut next = current.clone();
    let mut moved = Vec::new();
    // All removed first, then all set, so swapping two names works.
    for (from, to) in renames {
        let to = to.trim().to_owned();
        if !valid_env_name(&to) {
            return Err(bad_env_name(&to));
        }
        if let Some(v) = current.get(&from) {
            next.remove(&from);
            moved.push((to, v.clone()));
        }
    }
    next.extend(moved);
    Ok(next)
}

#[tauri::command]
pub fn features(state: State<'_, AppState>) -> Features {
    state.features()
}

/// The bundled Node.js and uv: whether each is in this copy, its version
/// and where it is.
#[tauri::command]
pub fn runtimes_status(state: State<'_, AppState>) -> RuntimesStatus {
    RuntimesStatus::from(state.runtimes())
}

#[tauri::command]
pub async fn server_set_enabled(
    state: State<'_, AppState>,
    name: String,
    enabled: bool,
) -> Res<()> {
    let _guard = state.guard().await;
    let engine = state.rt().engine.clone();
    let before = engine
        .list()
        .into_iter()
        .find(|s| s.name == name)
        .map(|s| s.enabled);
    engine
        .set_enabled(&name, enabled)
        .await
        .map_err(errors::engine)?;
    if let Err(e) = state.persist_servers().await {
        if before != Some(enabled)
            && let Err(re) = engine.set_enabled(&name, !enabled).await
        {
            tracing::error!(error = %re, name, "could not undo an unsaved pause/resume");
        }
        let kept = if enabled {
            "stays paused"
        } else {
            "keeps running"
        };
        return Err(format!("{e} “{name}” {kept}."));
    }
    Ok(())
}

/// Registers a rejected server again once the user fixed the cause.
#[tauri::command]
pub async fn server_retry(state: State<'_, AppState>, name: String) -> Res<()> {
    let _guard = state.guard().await;
    state.rt().engine.retry(&name).await.map_err(errors::engine)
}

/// The kill switch: `true` closes the tunnel at once and keeps it closed,
/// even after a relaunch; `false` dials again. Not a sign-out, and servers
/// stay as they are.
#[tauri::command]
pub async fn traffic_set_stopped(
    app: AppHandle,
    state: State<'_, AppState>,
    stopped: bool,
) -> Res<()> {
    state.set_traffic_stopped(&app, stopped).await
}

/// Closes the tunnel and dials again, e.g. after it stopped for good. Does
/// nothing while traffic is stopped.
#[tauri::command]
pub async fn tunnel_reconnect(state: State<'_, AppState>) -> Res<()> {
    let _guard = state.guard().await;
    let engine = state.rt().engine.clone();
    engine.stop().await.map_err(errors::engine)?;
    engine.start().await.map_err(errors::engine)
}

#[tauri::command]
pub async fn server_probe_http(url: String) -> ProbeResult {
    match normalize::local_url(&url) {
        Ok(u) => probe::probe_http(u.as_str()).await,
        Err(detail) => ProbeResult::Invalid { detail },
    }
}

/// `input` is what the user typed. Without a path, finds where the server
/// answers MCP (`/mcp`, then `/`); with one, probes it as is.
#[tauri::command]
pub async fn server_discover_http(input: String) -> Discovery {
    discover_input(&input).await
}

async fn discover_input(input: &str) -> Discovery {
    match normalize::parse_local(input) {
        Ok(l) if l.path_explicit => {
            let url = l.url.to_string();
            Discovery {
                result: probe::probe_http(&url).await,
                tried: vec![url.clone()],
                url,
            }
        }
        Ok(l) => probe::discover_http(l.url.as_str()).await,
        Err(detail) => Discovery {
            url: input.to_owned(),
            result: ProbeResult::Invalid { detail },
            tried: Vec::new(),
        },
    }
}

#[tauri::command]
pub fn tunnel_status(state: State<'_, AppState>) -> TunnelState {
    state.rt().engine.tunnel_state()
}

#[tauri::command]
pub async fn settings_get(state: State<'_, AppState>) -> Res<SettingsView> {
    Ok(state.settings().await)
}

/// `urls: null` resets to defaults; a field left out keeps its saved value.
/// Takes effect at once: the tunnel and sign-in restart with the new
/// endpoints.
#[tauri::command]
pub async fn settings_set(
    app: AppHandle,
    state: State<'_, AppState>,
    urls: Option<UrlEdit>,
) -> Res<SettingsView> {
    let urls = urls.map(validate_urls).transpose()?;
    state.set_endpoints(&app, urls).await?;
    Ok(state.settings().await)
}

/// Saves "Keep this computer awake" and applies it at once. Returns what
/// took effect: if this system can't hold it, it comes back off.
#[tauri::command]
pub async fn keep_awake_set(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Res<KeepAwakeView> {
    let _guard = state.guard().await;
    state.set_keep_awake(&app, enabled).await
}

/// The tray's Quit, for when there is no tray icon to quit from.
#[tauri::command]
pub fn app_quit(app: AppHandle) {
    crate::quit(&app);
}

/// Saves "Show in menu bar / system tray" and "tray only" (a field left
/// out keeps its value) and applies them at once. Hiding the icon while
/// tray only is on is refused.
#[tauri::command]
pub async fn presence_set(
    app: AppHandle,
    state: State<'_, AppState>,
    icon: Option<bool>,
    tray_only: Option<bool>,
) -> Res<PresenceView> {
    let _guard = state.guard().await;
    state.set_presence(&app, icon, tray_only).await
}

/// Saves "Check for updates" and applies it at once: off stops the checks
/// and clears a shown notice, on checks again shortly.
#[tauri::command]
pub async fn update_check_set(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Res<UpdateView> {
    let _guard = state.guard().await;
    state.set_update_check(&app, enabled).await
}

/// Downloads and installs the update, then restarts mcpwarp. Returns at
/// once; `update:changed` follows it.
#[tauri::command]
pub async fn update_install(app: AppHandle, state: State<'_, AppState>) -> Res<UpdateView> {
    Ok(state.updates().install(&app))
}

/// Stops the download, or clears the failure.
#[tauri::command]
pub fn update_cancel(app: AppHandle, state: State<'_, AppState>) -> UpdateView {
    state.updates().cancel(&app)
}

fn validate_urls(u: UrlEdit) -> Res<UrlEdit> {
    fn check(label: &str, v: Option<String>, schemes: &[&str]) -> Res<Option<String>> {
        let Some(v) = v else { return Ok(None) };
        let v = v.trim().trim_end_matches('/');
        let parsed =
            url::Url::parse(v).map_err(|_| format!("The {label} isn't a valid address."))?;
        if !schemes.contains(&parsed.scheme()) || parsed.host_str().is_none() {
            return Err(format!(
                "The {label} must start with {}.",
                schemes
                    .iter()
                    .map(|s| format!("{s}://"))
                    .collect::<Vec<_>>()
                    .join(" or ")
            ));
        }
        Ok(Some(v.to_owned()))
    }
    Ok(UrlEdit {
        auth_url: check("sign-in address", u.auth_url, &["https", "http"])?,
        connect_url: check("tunnel address", u.connect_url, &["wss", "ws"])?,
        web_url: check("dashboard address", u.web_url, &["https", "http"])?,
    })
}

#[tauri::command]
pub fn server_logs(state: State<'_, AppState>, name: String) -> Vec<LogLine> {
    state.rt().engine.logs(&name)
}

#[tauri::command]
pub fn server_logs_clear(state: State<'_, AppState>, name: String) {
    state.rt().engine.log_book().clear(&name);
}

#[tauri::command]
pub fn copy_to_clipboard(app: AppHandle, text: String) -> Res<()> {
    app.clipboard().write_text(text).map_err(|e| {
        tracing::warn!(error = %e, "clipboard write failed");
        "Couldn't copy to the clipboard.".to_owned()
    })
}

#[tauri::command]
pub fn open_url(app: AppHandle, url: String) -> Res<()> {
    open_external(&app, &url)
}

/// Also used by the tray's Dashboard and Docs. The opener spawns `open`
/// (`xdg-open` on Linux), so it holds [`stdio_bridge::FORK_LOCK`] like
/// every spawn: a port being picked for a server never ends up in it.
pub fn open_external(app: &AppHandle, url: &str) -> Res<()> {
    let url = normalize::external_url(url)?;
    let _fork = stdio_bridge::FORK_LOCK
        .write()
        .unwrap_or_else(|e| e.into_inner());
    app.opener()
        .open_url(url.as_str(), None::<&str>)
        .map_err(|e| {
            tracing::warn!(error = %e, "could not open the browser");
            "Couldn't open your browser.".to_owned()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_input_is_normalised() {
        let t: TargetInput =
            serde_json::from_value(serde_json::json!({"type": "http", "url": "3000"})).unwrap();
        let (target, env) = t.into_target().unwrap();
        assert_eq!(
            target.http_url().unwrap().as_str(),
            "http://127.0.0.1:3000/mcp"
        );
        assert!(env.is_empty());
        assert!(
            serde_json::from_value::<TargetInput>(serde_json::json!({"type": "package"})).is_err()
        );
    }

    #[test]
    fn removing_a_server_forgets_its_settings() {
        use mcpwarp_core::processes::MemorySecrets;
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecrets::default());
        let one = BTreeMap::from([("K".to_owned(), "v".to_owned())]);
        let targets = [
            (
                "web",
                Target::Http {
                    url: "http://127.0.0.1:3000/mcp".parse().unwrap(),
                },
            ),
            (
                "cmd",
                Target::Stdio {
                    command: "npx".into(),
                    args: vec![],
                    env_keys: vec!["K".into()],
                    cwd: None,
                    transport: Transport::Stdio,
                    mcp_version: McpVersionSetting::Auto,
                },
            ),
            (
                "pkg",
                Target::Unknown(serde_json::json!({"type": "package"})),
            ),
        ];
        tauri::async_runtime::block_on(async {
            for (name, target) in &targets {
                secrets.save_env(name, &one).unwrap();
                let looked = forget_env(secrets.clone(), name, target).await.unwrap();
                let left = secrets.load_env(name).unwrap();
                match target {
                    Target::Http { .. } => assert!(!looked && left == one, "{name}"),
                    _ => assert!(looked && left.is_empty(), "{name}"),
                }
            }
        });
    }

    #[test]
    fn custom_commands_split_names_from_values() {
        let t: TargetInput = serde_json::from_value(serde_json::json!({
            "type": "stdio", "command": " npx ",
            "args": ["-y", "", "@modelcontextprotocol/server-everything"],
            "env": {" TOKEN ": "s3cret", "B": ""}
        }))
        .unwrap();
        let (target, env) = t.into_target().unwrap();
        assert_eq!(
            target,
            Target::Stdio {
                command: "npx".into(),
                // Kept as sent, like `node ""`: the UI already drops blank lines.
                args: vec![
                    "-y".into(),
                    "".into(),
                    "@modelcontextprotocol/server-everything".into()
                ],
                env_keys: vec!["B".into(), "TOKEN".into()],
                cwd: None,
                transport: Transport::Stdio,
                mcp_version: McpVersionSetting::Auto,
            }
        );
        assert_eq!(env["TOKEN"], "s3cret");
        // Values never reach the config, nor a debug print.
        assert!(!serde_json::to_string(&target).unwrap().contains("s3cret"));
        let input: TargetInput = serde_json::from_value(serde_json::json!({
            "type": "stdio", "command": "x", "args": ["--key=hunter2"], "env": {"T": "s3cret"}
        }))
        .unwrap();
        let shown = format!("{input:?}");
        assert!(
            !shown.contains("s3cret") && !shown.contains("hunter2"),
            "{shown}"
        );

        let bad = |v: serde_json::Value| {
            serde_json::from_value::<TargetInput>(v)
                .unwrap()
                .into_target()
                .unwrap_err()
        };
        assert_eq!(
            bad(serde_json::json!({"type":"stdio","command":"  "})),
            "Enter the command to run."
        );
        assert!(
            bad(serde_json::json!({"type":"stdio","command":"x","env":{"A-B":"1"}}))
                .contains("A-B")
        );
        assert!(
            bad(serde_json::json!({"type":"stdio","command":"x","cwd":"rel/dir"}))
                .contains("full path")
        );
    }

    #[test]
    fn a_custom_command_is_saved_as_typed() {
        let t: TargetInput = serde_json::from_value(serde_json::json!({
            "type": "stdio", "command": "~/bin/x", "args": ["~/y"], "cwd": " ~/z "
        }))
        .unwrap();
        let (target, _) = t.into_target().unwrap();
        assert_eq!(
            serde_json::to_value(&target).unwrap(),
            serde_json::json!({"type": "stdio", "command": "~/bin/x", "args": ["~/y"], "cwd": "~/z"})
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_picked_app_is_its_mcp_program_or_its_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("My Studio.app");
        let bin = app.join("Contents/MacOS");
        std::fs::create_dir_all(&bin).unwrap();
        assert_eq!(
            serde_json::to_value(picked(app.clone())).unwrap(),
            serde_json::json!({"app": "My Studio"})
        );
        let mcp = bin.join("StudioMCP");
        std::fs::write(&mcp, b"").unwrap();
        std::fs::set_permissions(&mcp, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            serde_json::to_value(picked(app)).unwrap(),
            serde_json::json!({"path": mcp})
        );
        assert_eq!(picked("/bin/ls".into()), Picked::Path("/bin/ls".into()));
    }

    #[test]
    fn web_server_mode_is_carried_through_and_checked() {
        let t: TargetInput = serde_json::from_value(serde_json::json!({
            "type": "package", "registry": "npm", "package": "nest-mcp", "version": "1.0.0",
            "transport": {"mode": "http", "path": " /api/mcp "}
        }))
        .unwrap();
        let (target, _) = t.into_target().unwrap();
        assert_eq!(
            target.transport(),
            Some(&Transport::Http {
                port: None,
                path: Some("/api/mcp".into())
            })
        );
        // An empty path means "find it".
        let p: PackageInput = serde_json::from_value(serde_json::json!({
            "registry": "npm", "package": "nest-mcp",
            "transport": {"mode": "http", "port": 8080, "path": "  "}, "port_hint": 3000
        }))
        .unwrap();
        let spec = p.into_test_spec().unwrap();
        assert_eq!(
            spec.transport,
            Transport::Http {
                port: Some(8080),
                path: None
            }
        );
        assert_eq!(spec.port_hint, Some(3000));
        // Left out: stdio, as before.
        let p: PackageInput =
            serde_json::from_value(serde_json::json!({"registry": "npm", "package": "x"})).unwrap();
        assert_eq!(p.into_test_spec().unwrap().transport, Transport::Stdio);
        assert_eq!(
            checked_transport(Transport::Http {
                port: Some(0),
                path: None
            })
            .unwrap_err(),
            "The port must be a number from 1 to 65535."
        );
        assert!(
            checked_transport(Transport::Http {
                port: None,
                path: Some("mcp".into())
            })
            .unwrap_err()
            .contains("start with /")
        );
        assert!(
            serde_json::from_value::<TargetInput>(serde_json::json!({
                "type": "stdio", "command": "x", "transport": {"mode": "http", "port": 70000}
            }))
            .is_err(),
            "not a port"
        );
    }

    #[test]
    fn package_targets_pin_a_version_and_split_names_from_values() {
        let t: TargetInput = serde_json::from_value(serde_json::json!({
            "type": "package", "registry": "npm", "package": " @modelcontextprotocol/server-github ",
            "version": "2025.4.8", "args": ["--x"], "env": {"GITHUB_TOKEN": "ghp_s3cret"}
        }))
        .unwrap();
        let shown = format!("{t:?}");
        assert!(!shown.contains("ghp_s3cret"), "{shown}");
        let (target, env) = t.into_target().unwrap();
        assert_eq!(
            target,
            Target::Package {
                registry: Registry::Npm,
                package: "@modelcontextprotocol/server-github".into(),
                version: "2025.4.8".into(),
                command: None,
                args: vec!["--x".into()],
                env_keys: vec!["GITHUB_TOKEN".into()],
                cwd: None,
                transport: Transport::Stdio,
                mcp_version: McpVersionSetting::Auto,
            }
        );
        assert_eq!(env["GITHUB_TOKEN"], "ghp_s3cret");
        let bad = |v: serde_json::Value| {
            serde_json::from_value::<TargetInput>(v)
                .unwrap()
                .into_target()
                .unwrap_err()
        };
        // server_add resolves the version first; unresolved never saves.
        assert_eq!(
            bad(
                serde_json::json!({"type":"package","registry":"pypi","package":"x","version":"latest"})
            ),
            "Choose a version first."
        );
        assert!(
            bad(serde_json::json!({"type":"package","registry":"pypi","package":"@a/b","version":"1.0"}))
                .contains("isn't a PyPI package name")
        );
        let spec: PackageInput = serde_json::from_value(serde_json::json!({
            "registry": "pypi", "package": "mcp-server-fetch", "version": " ",
            "env": {"A-B": "1"}
        }))
        .unwrap();
        assert!(spec.into_test_spec().unwrap_err().contains("A-B"));
        let spec: PackageInput = serde_json::from_value(serde_json::json!({
            "registry": "pypi", "package": "mcp-server-fetch", "version": " "
        }))
        .unwrap();
        assert_eq!(spec.into_test_spec().unwrap().version, None);
    }

    #[test]
    fn renaming_a_setting_keeps_its_value() {
        let s = |a: &str| a.to_owned();
        let current = BTreeMap::from([(s("TOKEN"), s("t")), (s("A"), s("a")), (s("B"), s("b"))]);
        let next = apply_renames(
            &current,
            BTreeMap::from([
                (s("TOKEN"), s(" GITHUB_TOKEN ")),
                (s("A"), s("B")),
                (s("B"), s("A")),
            ]),
        )
        .unwrap();
        assert_eq!(
            next,
            BTreeMap::from([
                (s("GITHUB_TOKEN"), s("t")),
                (s("A"), s("b")),
                (s("B"), s("a"))
            ]),
            "a swap works too"
        );
        // A name with no saved value moves nothing; a bad new name is refused.
        assert_eq!(
            apply_renames(&current, BTreeMap::from([(s("X"), s("Y"))])).unwrap(),
            current
        );
        assert!(apply_renames(&current, BTreeMap::from([(s("A"), s("1x"))])).is_err());
    }

    #[tokio::test]
    async fn resolving_keeps_an_exact_version_without_asking() {
        let p: PackageInput = serde_json::from_value(serde_json::json!({
            "registry": "npm", "package": "server-x", "version": "1.2.3"
        }))
        .unwrap();
        // An exact version never asks the registry.
        let never = |_: Registry, _: String| async { panic!("asked the registry") };
        assert_eq!(
            resolve_version(&p, never).await.unwrap(),
            ("server-x".into(), "1.2.3".into())
        );
        // Otherwise the registry's answer counts: its spelling and version,
        // or its words for a miss.
        let latest = PackageInput { version: None, ..p };
        let found = |r: Registry, pkg: String| async move {
            assert_eq!((r, pkg.as_str()), (Registry::Npm, "server-x"));
            Lookup::Found(registry::Found {
                found: true,
                registry: Registry::Npm,
                package: "server-x".into(),
                version: "2.0.0".into(),
                latest: "2.0.0".into(),
                versions: vec![],
                description: None,
                homepage: None,
                bins: None,
            })
        };
        assert_eq!(
            resolve_version(&latest, found).await.unwrap(),
            ("server-x".into(), "2.0.0".into())
        );
        let offline = |r: Registry, _: String| async move { registry::unavailable(r) };
        assert_eq!(
            resolve_version(&latest, offline).await.unwrap_err(),
            "Can't check npm right now (offline?)."
        );
    }

    /// A local server that answers every request with a 404.
    async fn not_found_server() -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                    let done = text.find("\r\n\r\n").is_some_and(|end| {
                        let len = text
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        buf.len() >= end + 4 + len
                    });
                    if n == 0 || done {
                        break;
                    }
                }
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        port
    }

    #[tokio::test]
    async fn discovery_takes_what_the_user_typed() {
        let port = not_found_server().await;
        let d = discover_input(&port.to_string()).await;
        assert_eq!(
            d.tried,
            [
                format!("http://127.0.0.1:{port}/mcp"),
                format!("http://127.0.0.1:{port}/")
            ]
        );
        assert_eq!(d.url, format!("http://127.0.0.1:{port}/mcp"));
        assert!(
            matches!(d.result, ProbeResult::NotMcp { status: 404, .. }),
            "{d:?}"
        );

        let d = discover_input(&format!("{port}/")).await;
        assert_eq!(d.tried, [format!("http://127.0.0.1:{port}/")]);

        let d = discover_input("https://localhost:1").await;
        assert!(matches!(d.result, ProbeResult::Invalid { .. }), "{d:?}");
    }

    #[test]
    fn endpoint_urls_are_checked() {
        let good = UrlEdit {
            auth_url: Some("https://auth.dev.mcpwarp.io/".into()),
            connect_url: Some("wss://connect.dev.mcpwarp.io".into()),
            web_url: Some("https://web.dev.mcpwarp.io".into()),
        };
        let v = validate_urls(good.clone()).unwrap();
        assert_eq!(v.auth_url.as_deref(), Some("https://auth.dev.mcpwarp.io"));
        let bad = UrlEdit {
            connect_url: Some("https://connect.mcpwarp.io".into()),
            ..good
        };
        assert!(validate_urls(bad).unwrap_err().contains("wss://"));
    }

    #[test]
    fn omitted_endpoint_fields_stay_omitted() {
        let edit: UrlEdit =
            serde_json::from_value(serde_json::json!({"web_url": "https://web.example"})).unwrap();
        let v = validate_urls(edit).unwrap();
        assert_eq!(v.auth_url, None);
        assert_eq!(v.connect_url, None);
        assert_eq!(v.web_url.as_deref(), Some("https://web.example"));
        let pinned: UrlEdit =
            serde_json::from_value(serde_json::json!({"auth_url": null, "connect_url": null}))
                .unwrap();
        assert_eq!(validate_urls(pinned).unwrap(), UrlEdit::default());
    }
}
