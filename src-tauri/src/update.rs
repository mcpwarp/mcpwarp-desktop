//! Updates: the "new version available" notice, and installing it once the
//! user asks (docs/ARCHITECTURE.md, "Updates").
//!
//! The notice: one task per app run while the setting is on, a check
//! [`FIRST_CHECK`] after it starts, then [`EVERY`] after an answer or
//! [`RETRY`] after a check that couldn't find out (failures are quiet). The
//! timers count time the app is running and awake. Turning the setting off
//! aborts the task and clears a shown notice; turning it on starts a fresh
//! task.
//!
//! An install checks again, downloads, and lets [`Release::replace`] put the
//! new version in place. Nothing is written before the download passed the
//! signature check of the updater plugin.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::Serialize;
use tauri::utils::config::BundleType;
use tauri::utils::platform::{bundle_type, current_exe};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_updater::{Error, UpdaterExt};
use tokio::task::{AbortHandle, JoinHandle};

use crate::events;
use crate::state::AppState;

const RELEASE_PAGE: &str = "https://github.com/mcpwarp/mcpwarp-desktop/releases/tag";
const FIRST_CHECK: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// After a failure: at launch the network may not be up yet.
const RETRY: Duration = Duration::from_secs(60 * 60);
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A download may take as long as it needs, but not go quiet for this long.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// The dialog counts in whole megabytes, so more events would be wasted.
const PROGRESS_STEP: u64 = 1_000_000;
/// In the app's data folder: the version an update is about to start.
const EXPECTED_FILE: &str = "updating-to";

/// What `snapshot` carries, `update_check_set`, `update_install` and
/// `update_cancel` return, and `update:changed` sends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateView {
    pub enabled: bool,
    pub available: Option<Available>,
    pub install: Option<Install>,
}

/// A release newer than the running app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Available {
    pub version: String,
    /// Its release page, built from `version`, never taken from the answer.
    pub url: String,
    pub how: How,
}

/// What the notice leads to for this copy of the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// mcpwarp replaces itself.
    Install,
    /// macOS, run from the DMG or translocated: nothing can be replaced there.
    MoveFirst,
    /// Installed from the .msi: the setup.exe takes over from it.
    SetupExe,
    /// The download page: the .deb, and every build that isn't installed.
    Download,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Install {
    Downloading {
        version: String,
        received: u64,
        total: Option<u64>,
    },
    Installing,
    Failed(Failure),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Failure {
    pub why: Why,
    /// Where the previous app is, for [`Why::OldAppMoved`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// The click's own check failed, so no download began.
    Check,
    /// The download failed.
    Network,
    Signature,
    DiskFull,
    NotAllowed,
    Withdrawn,
    OldAppMoved,
    Other,
}

impl From<Why> for Failure {
    fn from(why: Why) -> Self {
        Self { why, path: None }
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        use std::io::ErrorKind;
        match e {
            Error::Reqwest(_) | Error::Network(_) | Error::ReleaseNotFound => Why::Network.into(),
            Error::Minisign(_)
            | Error::Base64(_)
            | Error::SignatureUtf8(_)
            | Error::SignedVersionMismatch { .. }
            | Error::MissingSignedVersion => Why::Signature.into(),
            Error::Io(e) => match e.kind() {
                ErrorKind::StorageFull | ErrorKind::QuotaExceeded => Why::DiskFull,
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => Why::NotAllowed,
                _ => Why::Other,
            }
            .into(),
            // The app's own folder is the last one tried, so it isn't writable.
            Error::TempDirNotOnSameMountPoint => Why::NotAllowed.into(),
            Error::PreviousAppNotRestored(path) => Self {
                why: Why::OldAppMoved,
                path: Some(path),
            },
            _ => Why::Other.into(),
        }
    }
}

/// A newer release and what an install does with it; tests have their own.
trait Release: Send + 'static {
    fn available(&self) -> Available;
    /// `progress` gets the bytes received so far and, if known, of how many.
    fn download(
        &self,
        progress: impl FnMut(u64, Option<u64>) + Send,
    ) -> impl Future<Output = Result<Vec<u8>, Failure>> + Send;
    /// Puts the new version in place and restarts into it.
    fn replace(self, bytes: Vec<u8>) -> impl Future<Output = Result<(), Failure>> + Send;
}

struct Found<R: Runtime> {
    app: AppHandle<R>,
    update: tauri_plugin_updater::Update,
}

/// Asks the configured endpoint, or `url`, for a release newer than this
/// app. No token is sent.
async fn check<R: Runtime>(
    app: &AppHandle<R>,
    url: Option<String>,
) -> Result<Option<Found<R>>, Failure> {
    let asked = async {
        let handle = app.clone();
        let agent = format!("mcpwarp-desktop/{}", app.package_info().version);
        let mut builder = app
            .updater_builder()
            .timeout(CHECK_TIMEOUT)
            .configure_client(move |client| {
                client
                    .user_agent(agent.as_str())
                    .connect_timeout(CONNECT_TIMEOUT)
                    .read_timeout(STALL_TIMEOUT)
            })
            .on_before_exit(move || before_installer(&handle));
        if let Some(url) = url {
            builder = builder.endpoints(vec![url.parse()?])?;
        }
        builder.build()?.check().await
    };
    match asked.await {
        Ok(Some(update)) => Ok(Some(Found {
            app: app.clone(),
            update,
        })),
        Ok(None) => {
            tracing::debug!("update check: nothing newer");
            Ok(None)
        }
        Err(e) => {
            tracing::debug!(error = %e, "update check failed");
            Err(e.into())
        }
    }
}

/// `MCPWARP_UPDATE_URL`, to try an update from another release. Release
/// builds of the plugin refuse anything but https.
fn url_override() -> Option<String> {
    std::env::var("MCPWARP_UPDATE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
}

impl<R: Runtime> Release for Found<R> {
    fn available(&self) -> Available {
        Available {
            version: self.update.version.clone(),
            url: format!("{RELEASE_PAGE}/v{}", self.update.version),
            how: how(
                installed_from(&self.app),
                &current_exe().unwrap_or_default(),
            ),
        }
    }

    async fn download(
        &self,
        mut progress: impl FnMut(u64, Option<u64>) + Send,
    ) -> Result<Vec<u8>, Failure> {
        let mut received = 0;
        let chunk = |n: usize, total| {
            received += n as u64;
            progress(received, total);
        };
        self.update.download(chunk, || {}).await.map_err(|e| {
            tracing::warn!(error = %e, "the update was not downloaded");
            e.into()
        })
    }

    /// macOS and the AppImage: the files are replaced first, so a failure
    /// leaves the servers alone. Windows: running files are locked, so
    /// [`before_installer`] stops everything once the installer is written,
    /// and the process ends inside `install`.
    async fn replace(self, bytes: Vec<u8>) -> Result<(), Failure> {
        let Self { app, update } = self;
        let state = app.state::<AppState>();
        let expected = app
            .path()
            .app_data_dir()
            .ok()
            .map(|d| d.join(EXPECTED_FILE));
        let files = async {
            if let Some(file) = &expected
                && let Err(e) = std::fs::write(file, &update.version)
            {
                tracing::warn!(error = %e, "could not note the version being installed");
            }
            tauri::async_runtime::spawn_blocking(move || update.install(bytes))
                .await
                .unwrap_or_else(|e| Err(e.into()))
                .map_err(|e| {
                    tracing::warn!(error = %e, "the update was not installed");
                    Failure::from(e)
                })
        };
        match replace_files(&state.quitting, &state.replacing, files).await {
            Ok(true) => {
                state.shutdown().await;
                app.request_restart();
                Ok(())
            }
            Ok(false) => Ok(()),
            // Windows didn't start the installer, and the servers are down.
            // The next start says so.
            Err(_) if state.is_shut_down() => {
                app.request_restart();
                Ok(())
            }
            Err(e) => {
                if let Some(file) = expected {
                    let _ = std::fs::remove_file(file);
                }
                Err(e)
            }
        }
    }
}

/// Runs `files` unless the app is quitting. Returns whether the caller now
/// ends the app; if not, Quit does, and it waits for `replacing` first.
async fn replace_files(
    quitting: &AtomicBool,
    replacing: &tokio::sync::Mutex<()>,
    files: impl Future<Output = Result<(), Failure>>,
) -> Result<bool, Failure> {
    let _lock = replacing.lock().await;
    if quitting.load(Ordering::SeqCst) {
        return Ok(false);
    }
    files.await?;
    Ok(!quitting.swap(true, Ordering::SeqCst))
}

/// Windows, on a blocking thread, with the installer written but not
/// started. If the user pressed Quit meanwhile, the app ends here and the
/// installer never runs.
fn before_installer<R: Runtime>(app: &AppHandle<R>) {
    let state = app.state::<AppState>();
    let quit = state.quitting.swap(true, Ordering::SeqCst);
    tauri::async_runtime::block_on(state.shutdown());
    app.cleanup_before_exit();
    if quit {
        if let Ok(dir) = app.path().app_data_dir() {
            let _ = std::fs::remove_file(dir.join(EXPECTED_FILE));
        }
        std::process::exit(0);
    }
}

/// The version an update was about to start before this launch, once.
pub fn take_expected(data_dir: &Path) -> Option<String> {
    let file = data_dir.join(EXPECTED_FILE);
    let version = std::fs::read_to_string(&file).ok()?;
    let _ = std::fs::remove_file(file);
    Some(version)
}

/// The banner for a launch after an update that didn't happen.
pub fn not_updated(expected: &str, current: &str) -> Option<String> {
    (expected != current).then(|| {
        format!(
            "mcpwarp wasn't updated to {expected}. You still have {current}, and your servers are starting as usual."
        )
    })
}

/// The bundle this copy came from; `None` if unknown. The plugin replaces
/// the file `APPIMAGE` names, so an AppImage counts only if that is its own.
fn installed_from<R: Runtime>(app: &AppHandle<R>) -> Option<BundleType> {
    #[cfg(target_os = "linux")]
    {
        let env = app.env();
        let own = env.appimage.is_some()
            && env.appdir.is_some_and(|dir| {
                runs_from_appimage(&current_exe().unwrap_or_default(), Path::new(&dir))
            });
        if !own {
            return bundle_type().filter(|b| *b != BundleType::AppImage);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = app;
    bundle_type()
}

/// Whether the AppImage's own runtime started `program`: then it set
/// `APPIMAGE` and `APPDIR`, and the folder in `APPDIR` has one of its names.
/// A copy unpacked by hand can inherit both from the AppImage it was started
/// from, or set `APPDIR` to its own folder and inherit only `APPIMAGE`.
#[cfg(any(target_os = "linux", test))]
fn runs_from_appimage(program: &Path, appdir: &Path) -> bool {
    let Ok(appdir) = appdir.canonicalize() else {
        return false;
    };
    let name = appdir.file_name().unwrap_or_default().to_string_lossy();
    (name.starts_with(".mount_") || name.starts_with("appimage_extracted_"))
        && program.starts_with(&appdir)
}

/// On macOS `bundle` is always `App`, even for a dev build, so the path of
/// the `program` decides.
fn how(bundle: Option<BundleType>, program: &Path) -> How {
    match bundle {
        Some(BundleType::Nsis | BundleType::AppImage) => How::Install,
        Some(BundleType::Msi) => How::SetupExe,
        Some(BundleType::App) => match program.ancestors().nth(3) {
            Some(app) if app.extension().is_some_and(|e| e == "app") => {
                if on_read_only_disk(app) {
                    How::MoveFirst
                } else {
                    How::Install
                }
            }
            _ => How::Download,
        },
        _ => How::Download,
    }
}

/// Not just a folder of someone else's: for that one macOS asks for an
/// administrator's password.
#[cfg(target_os = "macos")]
fn on_read_only_disk(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: a valid NUL-terminated string that outlives the call.
    let denied = unsafe { libc::access(path.as_ptr(), libc::W_OK) } != 0;
    denied && std::io::Error::last_os_error().raw_os_error() == Some(libc::EROFS)
}

#[cfg(not(target_os = "macos"))]
fn on_read_only_disk(_: &Path) -> bool {
    false
}

#[derive(Default)]
struct Inner {
    /// Running exactly while the setting is on.
    task: Option<JoinHandle<()>>,
    available: Option<Available>,
    /// Bumped by every start and stop, so an aborted task that already had
    /// its answer can't bring a notice back.
    generation: u64,
    install: Option<Install>,
    /// The task behind `install`.
    installing: Option<AbortHandle>,
    /// Bumped by every install and cancel, for the same reason.
    attempt: u64,
}

impl Inner {
    fn view(&self) -> UpdateView {
        UpdateView {
            enabled: self.task.is_some(),
            available: self.available.clone(),
            install: self.install.clone(),
        }
    }

    fn busy(&self) -> bool {
        matches!(
            self.install,
            Some(Install::Downloading { .. } | Install::Installing)
        )
    }
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
pub struct Updates(Arc<Mutex<Inner>>);

impl Updates {
    pub fn view(&self) -> UpdateView {
        lock(&self.0).view()
    }

    /// Starts or stops checking for a release newer than this app; changes
    /// go out as `update:changed`. An install that is running goes on.
    pub fn set(&self, app: &AppHandle, enabled: bool) -> UpdateView {
        let handle = app.clone();
        let check = move || {
            let app = handle.clone();
            async move { check(&app, url_override()).await }
        };
        self.toggle(enabled, check, publisher(app))
    }

    /// Installs the release the notice is about, or an even newer one. While
    /// one is being installed it only returns the state.
    pub fn install(&self, app: &AppHandle) -> UpdateView {
        let handle = app.clone();
        let check = move || async move { check(&handle, url_override()).await };
        self.start(check, publisher(app))
    }

    /// Stops a download, or clears a failure. Once files are being replaced
    /// it does nothing.
    pub fn cancel(&self, app: &AppHandle) -> UpdateView {
        self.stop(publisher(app))
    }

    /// `publish` gets the view whenever it changes.
    fn toggle<C, F, U, P>(&self, enabled: bool, check: C, publish: P) -> UpdateView
    where
        C: Fn() -> F + Send + 'static,
        F: Future<Output = Result<Option<U>, Failure>> + Send + 'static,
        U: Release,
        P: Fn(&UpdateView) + Send + Sync + 'static,
    {
        let publish = Arc::new(publish);
        let mut inner = lock(&self.0);
        let before = inner.view();
        if enabled && inner.task.is_none() {
            inner.generation += 1;
            // Tokio's, not Tauri's: callers are on Tauri's runtime, tests on
            // their own paused one.
            inner.task = Some(tokio::spawn(run(
                self.0.clone(),
                inner.generation,
                check,
                publish.clone(),
            )));
        } else if !enabled && let Some(task) = inner.task.take() {
            inner.generation += 1;
            task.abort();
            inner.available = None;
        }
        let after = inner.view();
        if after != before {
            publish(&after);
        }
        after
    }

    fn start<C, F, U, P>(&self, check: C, publish: P) -> UpdateView
    where
        C: FnOnce() -> F + Send + 'static,
        F: Future<Output = Result<Option<U>, Failure>> + Send + 'static,
        U: Release,
        P: Fn(&UpdateView) + Send + Sync + 'static,
    {
        let mut inner = lock(&self.0);
        let Some(version) = inner
            .available
            .as_ref()
            .filter(|a| a.how == How::Install && !inner.busy())
            .map(|a| a.version.clone())
        else {
            return inner.view();
        };
        inner.attempt += 1;
        inner.install = Some(Install::Downloading {
            version,
            received: 0,
            total: None,
        });
        let this = Attempt {
            inner: self.0.clone(),
            number: inner.attempt,
            publish,
        };
        let view = inner.view();
        (this.publish)(&view);
        let task = tokio::spawn(async move {
            if let Err(failure) = install(&this, check).await {
                this.step(|i| i.install = Some(Install::Failed(failure)));
            }
        });
        inner.installing = Some(task.abort_handle());
        view
    }

    fn stop(&self, publish: impl Fn(&UpdateView)) -> UpdateView {
        let mut inner = lock(&self.0);
        if inner.install.is_some() && inner.install != Some(Install::Installing) {
            inner.attempt += 1;
            inner.install = None;
            if let Some(task) = inner.installing.take() {
                task.abort();
            }
            publish(&inner.view());
        }
        inner.view()
    }
}

fn publisher(app: &AppHandle) -> impl Fn(&UpdateView) + Send + Sync + 'static {
    let app = app.clone();
    move |view| {
        let _ = app.emit(events::UPDATE_CHANGED, view);
    }
}

async fn run<C, F, U, P>(inner: Arc<Mutex<Inner>>, generation: u64, check: C, publish: Arc<P>)
where
    C: Fn() -> F,
    F: Future<Output = Result<Option<U>, Failure>>,
    U: Release,
    P: Fn(&UpdateView),
{
    let mut wait = FIRST_CHECK;
    loop {
        tokio::time::sleep(wait).await;
        let Ok(found) = check().await else {
            wait = RETRY;
            continue;
        };
        wait = EVERY;
        let found = found.map(|r| r.available());
        let mut now = lock(&inner);
        // An install has its own, later answer.
        if now.generation != generation || now.busy() || now.available == found {
            continue;
        }
        if let Some(a) = &found {
            tracing::info!(version = a.version, "a newer mcpwarp is out");
        }
        now.available = found;
        publish(&now.view());
    }
}

/// One install, until it ends or is cancelled.
struct Attempt<P> {
    inner: Arc<Mutex<Inner>>,
    number: u64,
    publish: P,
}

impl<P: Fn(&UpdateView)> Attempt<P> {
    /// Changes and publishes the state; false if this attempt was cancelled.
    fn step(&self, change: impl FnOnce(&mut Inner)) -> bool {
        let mut now = lock(&self.inner);
        if now.attempt != self.number {
            return false;
        }
        change(&mut now);
        (self.publish)(&now.view());
        true
    }
}

async fn install<C, F, U, P>(this: &Attempt<P>, check: C) -> Result<(), Failure>
where
    C: FnOnce() -> F,
    F: Future<Output = Result<Option<U>, Failure>>,
    U: Release,
    P: Fn(&UpdateView) + Send + Sync,
{
    let Some(release) = check().await.map_err(|_| Why::Check)? else {
        this.step(|i| i.available = None);
        return Err(Why::Withdrawn.into());
    };
    let Available { version, how, .. } = release.available();
    let downloading = |received, total| {
        Some(Install::Downloading {
            version: version.clone(),
            received,
            total,
        })
    };
    let go = this.step(|i| {
        if i.task.is_some() {
            i.available = Some(release.available());
        }
        // Not `Install` any more: the app was moved since the notice.
        i.install = downloading(0, None).filter(|_| how == How::Install);
    });
    if !go || how != How::Install {
        return Ok(());
    }
    tracing::info!(version, "downloading the update");
    let mut shown = 0;
    let bytes = release
        .download(|received, total| {
            if received / PROGRESS_STEP != shown {
                shown = received / PROGRESS_STEP;
                this.step(|i| i.install = downloading(received, total));
            }
        })
        .await?;
    if !this.step(|i| i.install = Some(Install::Installing)) {
        return Ok(());
    }
    tracing::info!(version, "installing the update");
    release.replace(bytes).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;
    use tokio::time::{sleep, timeout};

    const SECOND: Duration = Duration::from_secs(1);

    /// A release whose download waits for `go`, if it has one.
    #[derive(Clone)]
    struct Fake {
        available: Available,
        go: Option<Arc<Notify>>,
        downloaded: Result<(), Failure>,
        /// What was put in place, in order.
        replaced: Arc<Mutex<Vec<String>>>,
    }

    impl Release for Fake {
        fn available(&self) -> Available {
            self.available.clone()
        }

        async fn download(
            &self,
            mut progress: impl FnMut(u64, Option<u64>) + Send,
        ) -> Result<Vec<u8>, Failure> {
            for received in [400_000, 1_200_000, 1_900_000, 2_500_000] {
                progress(received, Some(2_500_000));
            }
            if let Some(go) = &self.go {
                go.notified().await;
            }
            self.downloaded.clone().map(|()| Vec::new())
        }

        async fn replace(self, _: Vec<u8>) -> Result<(), Failure> {
            self.replaced.lock().unwrap().push(self.available.version);
            Ok(())
        }
    }

    fn fake(version: &str) -> Fake {
        Fake {
            available: Available {
                version: version.into(),
                url: format!("https://example.invalid/v{version}"),
                how: How::Install,
            },
            go: None,
            downloaded: Ok(()),
            replaced: Arc::default(),
        }
    }

    type Answer = Result<Option<Fake>, Failure>;

    fn newer(version: &str) -> Answer {
        Ok(Some(fake(version)))
    }

    fn offline() -> Answer {
        Err(Why::Network.into())
    }

    type Published = Arc<Mutex<Vec<UpdateView>>>;

    fn recorder() -> (Published, impl Fn(&UpdateView) + Send + Sync + 'static) {
        let log = Published::default();
        let sink = log.clone();
        (log, move |v: &UpdateView| {
            sink.lock().unwrap().push(v.clone())
        })
    }

    /// Answers `answers` in turn, then that nothing is newer; counts its calls.
    fn scripted(
        answers: impl IntoIterator<Item = Answer>,
    ) -> (
        Arc<AtomicUsize>,
        impl Fn() -> std::future::Ready<Answer> + Send + 'static,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let queue = Mutex::new(answers.into_iter().collect::<VecDeque<_>>());
        let counter = calls.clone();
        let check = move || {
            counter.fetch_add(1, Ordering::SeqCst);
            std::future::ready(queue.lock().unwrap().pop_front().unwrap_or(Ok(None)))
        };
        (calls, check)
    }

    fn calls(c: &AtomicUsize) -> usize {
        c.load(Ordering::SeqCst)
    }

    fn found(views: &Published) -> Vec<String> {
        views
            .lock()
            .unwrap()
            .iter()
            .filter_map(|v| v.available.as_ref().map(|u| u.version.clone()))
            .collect()
    }

    /// Checks that find `first`, past the first one.
    async fn noticed(first: Fake) -> Updates {
        let u = Updates::default();
        u.toggle(true, scripted([Ok(Some(first))]).1, |_: &UpdateView| {});
        sleep(FIRST_CHECK + SECOND).await;
        assert!(u.view().available.is_some());
        u
    }

    fn failed(why: Why) -> Option<Install> {
        Some(Install::Failed(why.into()))
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_check_waits_then_publishes_a_newer_version() {
        let u = Updates::default();
        let (log, publish) = recorder();
        let (n, check) = scripted([newer("0.2.0")]);
        let view = u.toggle(true, check, publish);
        assert_eq!(
            view,
            UpdateView {
                enabled: true,
                available: None,
                install: None
            }
        );
        sleep(FIRST_CHECK - SECOND).await;
        assert_eq!(calls(&n), 0);
        sleep(2 * SECOND).await;
        assert_eq!(calls(&n), 1);
        assert_eq!(u.view().available.unwrap().version, "0.2.0");
        assert_eq!(log.lock().unwrap().last(), Some(&u.view()));
        assert_eq!(found(&log), ["0.2.0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_newer_publishes_nothing_and_waits_a_day() {
        let u = Updates::default();
        let (log, publish) = recorder();
        let (n, check) = scripted([Ok(None)]);
        u.toggle(true, check, publish);
        sleep(FIRST_CHECK + SECOND).await;
        assert_eq!(calls(&n), 1);
        assert_eq!(log.lock().unwrap().len(), 1, "only the switch turning on");
        sleep(EVERY - 2 * SECOND).await;
        assert_eq!(calls(&n), 1);
        sleep(2 * SECOND).await;
        assert_eq!(calls(&n), 2);
        assert!(found(&log).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_check_is_retried_after_an_hour() {
        let u = Updates::default();
        let (log, publish) = recorder();
        let (n, check) = scripted([offline(), newer("0.2.0")]);
        u.toggle(true, check, publish);
        sleep(FIRST_CHECK + SECOND).await;
        assert_eq!(calls(&n), 1);
        sleep(RETRY - 2 * SECOND).await;
        assert_eq!(calls(&n), 1);
        sleep(2 * SECOND).await;
        assert_eq!(calls(&n), 2);
        assert_eq!(found(&log), ["0.2.0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_notice_goes_when_nothing_is_newer_but_not_when_a_check_fails() {
        let u = Updates::default();
        let (log, publish) = recorder();
        let (_, check) = scripted([newer("0.2.0"), offline(), Ok(None)]);
        u.toggle(true, check, publish);
        sleep(FIRST_CHECK + EVERY + SECOND).await;
        assert!(u.view().available.is_some());
        sleep(RETRY).await;
        assert_eq!(u.view().available, None);
        assert_eq!(log.lock().unwrap().last(), Some(&u.view()));
    }

    #[tokio::test(start_paused = true)]
    async fn turning_off_during_a_check_drops_its_result() {
        let u = Updates::default();
        let (log, publish) = recorder();
        let gate = Arc::new(Notify::new());
        let started = Arc::new(AtomicUsize::new(0));
        let check = {
            let (gate, started) = (gate.clone(), started.clone());
            move || {
                started.fetch_add(1, Ordering::SeqCst);
                let gate = gate.clone();
                async move {
                    gate.notified().await;
                    newer("0.2.0")
                }
            }
        };
        u.toggle(true, check, publish);
        sleep(FIRST_CHECK + SECOND).await;
        assert_eq!(calls(&started), 1, "the check is in flight");
        let off = u.toggle(false, scripted([]).1, |_: &UpdateView| {});
        assert!(!off.enabled);
        gate.notify_waiters();
        sleep(EVERY).await;
        assert_eq!(u.view().available, None);
        assert!(found(&log).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_from_before_a_toggle_never_publishes() {
        let u = Updates::default();
        u.toggle(true, scripted([]).1, |_: &UpdateView| {});
        let stale = u.0.lock().unwrap().generation;
        u.toggle(false, scripted([]).1, |_: &UpdateView| {});
        // The aborted task's loop, had it got its answer anyway.
        let (log, publish) = recorder();
        let (n, check) = scripted([newer("0.2.0")]);
        let still_running = timeout(
            FIRST_CHECK + SECOND,
            run(u.0.clone(), stale, check, Arc::new(publish)),
        )
        .await;
        assert!(still_running.is_err());
        assert_eq!(calls(&n), 1);
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(u.view().available, None);
    }

    #[tokio::test(start_paused = true)]
    async fn off_then_on_starts_over() {
        let u = Updates::default();
        let (log, publish) = recorder();
        let (old, check) = scripted([newer("0.2.0")]);
        u.toggle(true, check, publish);
        sleep(10 * SECOND).await;
        let (log2, publish2) = recorder();
        u.toggle(false, scripted([]).1, publish2);
        let (n, check) = scripted([newer("0.3.0")]);
        let (log3, publish3) = recorder();
        u.toggle(true, check, publish3);
        // Past when the old task would have checked; the new one waits its own delay.
        sleep(FIRST_CHECK - 5 * SECOND).await;
        assert_eq!((calls(&old), calls(&n)), (0, 0));
        sleep(10 * SECOND).await;
        assert_eq!((calls(&old), calls(&n)), (0, 1));
        assert!(found(&log).is_empty());
        assert!(found(&log2).is_empty());
        assert_eq!(found(&log3), ["0.3.0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn turning_off_clears_the_notice() {
        let u = noticed(fake("0.2.0")).await;
        let (log, publish) = recorder();
        let off = u.toggle(false, scripted([]).1, publish);
        let cleared = UpdateView {
            enabled: false,
            available: None,
            install: None,
        };
        assert_eq!(off, cleared);
        assert_eq!(u.view(), cleared);
        assert_eq!(*log.lock().unwrap(), [cleared]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_release_again_is_not_sent_again() {
        let u = Updates::default();
        let (log, publish) = recorder();
        let (n, check) = scripted([newer("0.2.0"), newer("0.2.0"), newer("0.3.0")]);
        u.toggle(true, check, publish);
        sleep(FIRST_CHECK + SECOND).await;
        sleep(EVERY).await;
        assert_eq!(calls(&n), 2);
        assert_eq!(found(&log), ["0.2.0"]);
        sleep(EVERY).await;
        assert_eq!(found(&log), ["0.2.0", "0.3.0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_install_takes_the_version_out_now_and_counts_in_megabytes() {
        let u = noticed(fake("0.2.0")).await;
        let next = fake("0.3.0");
        let replaced = next.replaced.clone();
        let (log, publish) = recorder();
        u.start(scripted([Ok(Some(next))]).1, publish);
        sleep(SECOND).await;
        let downloading = |version: &str, received, total| {
            Some(Install::Downloading {
                version: version.into(),
                received,
                total,
            })
        };
        let steps: Vec<_> = log
            .lock()
            .unwrap()
            .iter()
            .map(|v| v.install.clone())
            .collect();
        assert_eq!(
            steps,
            [
                downloading("0.2.0", 0, None),
                downloading("0.3.0", 0, None),
                downloading("0.3.0", 1_200_000, Some(2_500_000)),
                downloading("0.3.0", 2_500_000, Some(2_500_000)),
                Some(Install::Installing),
            ]
        );
        assert_eq!(u.view().available.unwrap().version, "0.3.0");
        assert_eq!(*replaced.lock().unwrap(), ["0.3.0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_taken_back_is_not_installed() {
        let u = noticed(fake("0.2.0")).await;
        u.start(scripted([Ok(None)]).1, |_: &UpdateView| {});
        sleep(SECOND).await;
        assert_eq!(u.view().install, failed(Why::Withdrawn));
        assert_eq!(u.view().available, None);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_copy_that_can_replace_itself_installs() {
        for how in [How::MoveFirst, How::SetupExe, How::Download] {
            let mut other = fake("0.2.0");
            other.available.how = how;
            let u = noticed(other.clone()).await;
            let (n, check) = scripted([]);
            u.start(check, |_: &UpdateView| {});
            sleep(SECOND).await;
            assert_eq!((calls(&n), u.view().install), (0, None), "{how:?}");

            // Found out only by the check of the click.
            let u = noticed(fake("0.2.0")).await;
            u.start(scripted([Ok(Some(other.clone()))]).1, |_: &UpdateView| {});
            sleep(SECOND).await;
            assert_eq!(u.view().install, None);
            assert_eq!(u.view().available.unwrap().how, how);
            assert!(other.replaced.lock().unwrap().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_install_at_a_time_and_the_timer_and_the_switch_leave_it_alone() {
        let mut first = fake("0.2.0");
        let go = Arc::new(Notify::new());
        first.go = Some(go.clone());
        let u = Updates::default();
        let (timer, check) = scripted([Ok(Some(first.clone())), newer("0.9.0")]);
        u.toggle(true, check, |_: &UpdateView| {});
        sleep(FIRST_CHECK + SECOND).await;
        u.start(scripted([Ok(Some(first.clone()))]).1, |_: &UpdateView| {});
        sleep(SECOND).await;
        let running = u.view();

        let (again, check) = scripted([newer("0.9.0")]);
        assert_eq!(u.start(check, |_: &UpdateView| {}), running);
        sleep(EVERY).await;
        assert_eq!((calls(&again), calls(&timer)), (0, 2));
        assert_eq!(u.view(), running, "the timer's answer is dropped");

        let off = u.toggle(false, scripted([]).1, |_: &UpdateView| {});
        assert_eq!((off.enabled, &off.install), (false, &running.install));
        go.notify_one();
        sleep(2 * EVERY).await;
        assert_eq!(*first.replaced.lock().unwrap(), ["0.2.0"]);
        assert_eq!(calls(&timer), 2, "no more checks");
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_stops_a_download_and_clears_a_failure_but_not_an_install() {
        let mut slow = fake("0.2.0");
        let go = Arc::new(Notify::new());
        slow.go = Some(go.clone());
        let u = noticed(fake("0.2.0")).await;
        u.start(scripted([Ok(Some(slow.clone()))]).1, |_: &UpdateView| {});
        sleep(SECOND).await;
        assert_eq!(u.stop(|_| {}).install, None);
        go.notify_one();
        sleep(SECOND).await;
        assert!(slow.replaced.lock().unwrap().is_empty());

        let mut bad = fake("0.2.0");
        bad.downloaded = Err(Why::Signature.into());
        u.start(scripted([Ok(Some(bad.clone()))]).1, |_: &UpdateView| {});
        sleep(SECOND).await;
        assert_eq!(u.view().install, failed(Why::Signature));
        assert!(bad.replaced.lock().unwrap().is_empty());
        assert_eq!(u.stop(|_| {}).install, None);
        assert!(u.view().available.is_some(), "it can be tried again");

        u.start(scripted([newer("0.2.0")]).1, |_: &UpdateView| {});
        sleep(SECOND).await;
        assert_eq!(u.stop(|_| {}).install, Some(Install::Installing));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_check_of_the_click_is_not_a_failed_download() {
        for answer in [offline(), Err(Why::Other.into())] {
            let u = noticed(fake("0.2.0")).await;
            u.start(scripted([answer]).1, |_: &UpdateView| {});
            sleep(SECOND).await;
            assert_eq!(u.view().install, failed(Why::Check));
            assert!(u.view().available.is_some());
        }
    }

    #[tokio::test]
    async fn nothing_is_replaced_while_quitting_and_a_failure_leaves_the_app_running() {
        let replacing = tokio::sync::Mutex::new(());
        let quitting = AtomicBool::new(true);
        let files = async { panic!("replaced while quitting") };
        assert_eq!(replace_files(&quitting, &replacing, files).await, Ok(false));
        let quitting = AtomicBool::new(false);
        let full = async { Err(Why::DiskFull.into()) };
        assert!(replace_files(&quitting, &replacing, full).await.is_err());
        assert!(!quitting.load(Ordering::SeqCst), "Quit still works");
        let files = async { Ok(()) };
        assert_eq!(replace_files(&quitting, &replacing, files).await, Ok(true));
        assert!(
            quitting.load(Ordering::SeqCst),
            "Quit leaves the restart alone"
        );
    }

    #[test]
    fn errors_become_reasons() {
        use std::io::ErrorKind;
        let why = |e: Error| Failure::from(e).why;
        let io = |k: ErrorKind| why(Error::Io(k.into()));
        assert_eq!(why(Error::Network("404".into())), Why::Network);
        assert_eq!(why(Error::ReleaseNotFound), Why::Network);
        assert_eq!(why(Error::MissingSignedVersion), Why::Signature);
        assert_eq!(why(Error::SignatureUtf8("x".into())), Why::Signature);
        let mismatch = Error::SignedVersionMismatch {
            signed: "0.1.0".into(),
            announced: "0.2.0".into(),
        };
        assert_eq!(why(mismatch), Why::Signature);
        assert_eq!(io(ErrorKind::StorageFull), Why::DiskFull);
        assert_eq!(io(ErrorKind::PermissionDenied), Why::NotAllowed);
        assert_eq!(io(ErrorKind::ReadOnlyFilesystem), Why::NotAllowed);
        assert_eq!(io(ErrorKind::NotFound), Why::Other);
        assert_eq!(why(Error::TempDirNotOnSameMountPoint), Why::NotAllowed);
        assert_eq!(why(Error::InvalidUpdaterFormat), Why::Other);
        assert_eq!(
            Failure::from(Error::PreviousAppNotRestored("/x/old.app".into())),
            Failure {
                why: Why::OldAppMoved,
                path: Some("/x/old.app".into())
            }
        );
    }

    #[test]
    fn each_kind_of_install_leads_somewhere() {
        let exe = Path::new("mcpwarp");
        assert_eq!(how(Some(BundleType::Nsis), exe), How::Install);
        assert_eq!(how(Some(BundleType::AppImage), exe), How::Install);
        assert_eq!(how(Some(BundleType::Msi), exe), How::SetupExe);
        assert_eq!(how(Some(BundleType::Deb), exe), How::Download);
        assert_eq!(how(None, exe), How::Download);
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("mcpwarp.app/Contents/MacOS/mcpwarp");
        std::fs::create_dir_all(app.parent().unwrap()).unwrap();
        assert_eq!(how(Some(BundleType::App), &app), How::Install);
        let dev = dir.path().join("target/debug/mcpwarp");
        assert_eq!(how(Some(BundleType::App), &dev), How::Download);
    }

    /// The folders and variables are those of a real AppImage.
    #[test]
    fn only_an_appimage_started_by_its_runtime_replaces_its_file() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let appdir = |name: &str| {
            let dir = tmp.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let mounted = appdir(".mount_a.AppIbMndAc");
        let extracted = appdir("appimage_extracted_9679f55d");
        let by_hand = appdir("squashfs-root");
        let program = |dir: &Path| dir.join("usr/bin/mcpwarp");
        assert!(runs_from_appimage(&program(&mounted), &mounted));
        assert!(runs_from_appimage(&program(&extracted), &extracted));
        // Unpacked by hand, started from another AppImage's terminal.
        assert!(!runs_from_appimage(&program(&by_hand), &mounted));
        assert!(!runs_from_appimage(&program(&by_hand), &by_hand));
        assert!(!runs_from_appimage(
            &program(&mounted),
            &tmp.join(".mount_gone")
        ));
    }

    /// Root of a running macOS: a sealed, read-only disk, like a mounted DMG.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_read_only_disk_is_not_a_folder_without_permission() {
        assert!(on_read_only_disk(Path::new("/")));
        assert!(!on_read_only_disk(Path::new("/Library")));
        assert!(!on_read_only_disk(tempfile::tempdir().unwrap().path()));
    }

    #[test]
    fn the_note_is_read_once() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(take_expected(dir.path()), None);
        std::fs::write(dir.path().join(EXPECTED_FILE), "0.1.6").unwrap();
        assert_eq!(take_expected(dir.path()).as_deref(), Some("0.1.6"));
        assert_eq!(take_expected(dir.path()), None);
        assert_eq!(not_updated("0.1.6", "0.1.6"), None);
        assert_eq!(
            not_updated("0.1.6", "0.1.5").unwrap(),
            "mcpwarp wasn't updated to 0.1.6. You still have 0.1.5, and your servers are starting as usual."
        );
    }

    #[test]
    fn view_shapes_match_the_ts_mirror() {
        let mut view = UpdateView {
            enabled: true,
            available: Some(Available {
                version: "0.1.6".into(),
                url: "u".into(),
                how: How::MoveFirst,
            }),
            install: Some(Install::Downloading {
                version: "0.1.6".into(),
                received: 1,
                total: None,
            }),
        };
        let json = |v: &UpdateView| serde_json::to_value(v).unwrap();
        assert_eq!(
            json(&view),
            serde_json::json!({
                "enabled": true,
                "available": {"version": "0.1.6", "url": "u", "how": "move_first"},
                "install": {"step": "downloading", "version": "0.1.6", "received": 1, "total": null}
            })
        );
        view.install = Some(Install::Installing);
        assert_eq!(
            json(&view)["install"],
            serde_json::json!({"step": "installing"})
        );
        view.install = failed(Why::DiskFull);
        assert_eq!(
            json(&view)["install"],
            serde_json::json!({"step": "failed", "why": "disk_full"})
        );
    }
}

/// With a mock app, so not on Windows (see `Cargo.toml`).
#[cfg(all(test, not(windows)))]
mod app_tests {
    use super::*;
    use tauri::utils::config::AppDirectoriesOverride;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

    /// An app that can quit, with all its folders in `dir`. Tauri's test
    /// runtime can't exit: it panics in the task of `quit`, after the
    /// shutdown these tests look at.
    fn running_app(dir: &Path) -> tauri::App<tauri::test::MockRuntime> {
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.config_mut().app.app_directories_override =
            Some(AppDirectoriesOverride::Root(dir.into()));
        let app = tauri::test::mock_builder().build(context).unwrap();
        assert_eq!(app.path().app_data_dir().unwrap(), dir);
        app.manage(tauri::async_runtime::block_on(async {
            AppState::idle(dir)
        }));
        app
    }

    #[test]
    fn quit_waits_for_files_being_replaced_and_then_shuts_down() {
        let dir = tempfile::tempdir().unwrap();
        let app = running_app(dir.path());
        let handle = app.handle().clone();
        let (replaced, done) = tokio::sync::oneshot::channel();
        let (begun, started) = std::sync::mpsc::channel();
        let install = tauri::async_runtime::spawn(async move {
            let state = handle.state::<AppState>();
            let files = async {
                begun.send(()).unwrap();
                done.await.unwrap();
                Ok(())
            };
            replace_files(&state.quitting, &state.replacing, files).await
        });
        started.recv().unwrap();

        let state = app.state::<AppState>();
        state.quit(app.handle());
        std::thread::sleep(Duration::from_millis(300));
        assert!(!state.is_shut_down(), "the files aren't in place yet");

        replaced.send(()).unwrap();
        let go_on = tauri::async_runtime::block_on(install).unwrap();
        assert_eq!(go_on, Ok(false), "no restart");
        let give_up = std::time::Instant::now() + 2 * crate::state::SHUTDOWN_TIMEOUT;
        while !state.is_shut_down() {
            assert!(std::time::Instant::now() < give_up, "quit never went on");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn the_servers_stop_before_the_installer_starts() {
        let dir = tempfile::tempdir().unwrap();
        let app = running_app(dir.path());
        let note = dir.path().join(EXPECTED_FILE);
        std::fs::write(&note, "0.2.0").unwrap();
        before_installer(app.handle());
        let state = app.state::<AppState>();
        assert!(state.is_shut_down());
        assert!(state.quitting.load(Ordering::SeqCst), "Quit is off now");
        assert!(note.exists(), "the next start needs it");
    }

    /// The app ends inside `before_installer`, so it runs in a child: this
    /// test again, with the folder in the environment.
    #[test]
    fn the_installer_never_starts_after_quit() {
        const DIR: &str = "MCPWARP_TEST_QUIT_BEFORE_INSTALLER";
        if let Some(dir) = std::env::var_os(DIR) {
            let app = running_app(Path::new(&dir));
            let state = app.state::<AppState>();
            state.quitting.store(true, Ordering::SeqCst);
            before_installer(app.handle());
            // Here the plugin would start the installer.
            std::process::exit(7);
        }
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join(EXPECTED_FILE);
        std::fs::write(&note, "0.2.0").unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "update::app_tests::the_installer_never_starts_after_quit",
            ])
            .env(DIR, dir.path())
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(0), "{child:?}");
        assert!(!note.exists(), "the next start must not expect 0.2.0");
    }

    /// An app with the plugin, version 0.1.0, as the real config sets it up.
    fn app() -> tauri::App<tauri::test::MockRuntime> {
        app_trusting(None)
    }

    /// The same, but it takes updates signed with the key `pubkey`.
    fn app_trusting(pubkey: Option<String>) -> tauri::App<tauri::test::MockRuntime> {
        let mut conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        if let Some(key) = pubkey {
            conf["plugins"]["updater"]["pubkey"] = key.into();
        }
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        let plugins = &mut context.config_mut().plugins.0;
        plugins.insert("updater".into(), conf["plugins"]["updater"].clone());
        tauri::test::mock_builder()
            .plugin(tauri_plugin_updater::Builder::new().build())
            .build(context)
            .unwrap()
    }

    async fn serving(latest: ResponseTemplate) -> (MockServer, Option<String>) {
        let server = MockServer::start().await;
        Mock::given(matchers::path("/latest.json"))
            .respond_with(latest)
            .mount(&server)
            .await;
        let url = format!("{}/latest.json", server.uri());
        (server, Some(url))
    }

    /// A `latest.json` with this machine's entry, whatever bundle it is.
    fn latest(version: &str, file: &str) -> ResponseTemplate {
        latest_signed(version, file, "bm90IGEgc2lnbmF0dXJl")
    }

    fn latest_signed(version: &str, file: &str, signature: &str) -> ResponseTemplate {
        let target = tauri_plugin_updater::target().unwrap();
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "version": version,
            "platforms": {target: {"url": file, "signature": signature}}
        }))
    }

    #[tokio::test]
    async fn a_valid_signature_counts_only_for_its_version() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let key = minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
            .unwrap();
        let app = app_trusting(Some(STANDARD.encode(key.pk.to_box().unwrap().to_string())));
        let file = vec![7; 1000];
        let sign = |comment| {
            let signed = minisign::sign(None, &key.sk, &file[..], Some(comment), None).unwrap();
            STANDARD.encode(signed.to_string())
        };
        let files = MockServer::start().await;
        Mock::given(matchers::path("/file"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(file.clone()))
            .mount(&files)
            .await;
        // The comment as `tauri signer sign` writes it.
        for (comment, want) in [
            ("timestamp:1\tfile:x\tversion:0.2.0", Ok(file.clone())),
            (
                "timestamp:1\tfile:x\tversion:0.1.9",
                Err(Why::Signature.into()),
            ),
            ("timestamp:1\tfile:x", Err(Why::Signature.into())),
        ] {
            let answer = latest_signed("0.2.0", &format!("{}/file", files.uri()), &sign(comment));
            let (_server, url) = serving(answer).await;
            let release = check(app.handle(), url).await.unwrap().unwrap();
            assert_eq!(release.download(|_, _| {}).await, want, "{comment}");
        }
    }

    #[tokio::test]
    async fn a_newer_release_is_found_without_a_token() {
        let app = app();
        let (server, url) = serving(latest("0.2.0", "https://evil.example/x")).await;
        let release = check(app.handle(), url).await.unwrap().unwrap();
        let available = release.available();
        assert_eq!(available.version, "0.2.0");
        assert_eq!(
            available.url,
            "https://github.com/mcpwarp/mcpwarp-desktop/releases/tag/v0.2.0"
        );
        assert_eq!(available.how, How::Download, "a test isn't installed");
        let req = &server.received_requests().await.unwrap()[0];
        assert!(req.headers.get("authorization").is_none());
        assert_eq!(req.headers["user-agent"], "mcpwarp-desktop/0.1.0");
    }

    #[tokio::test]
    async fn nothing_newer_and_no_answer_are_different() {
        let app = app();
        for version in ["0.1.0", "0.0.9"] {
            let (_server, url) = serving(latest(version, "https://x.example")).await;
            assert!(
                check(app.handle(), url).await.unwrap().is_none(),
                "{version}"
            );
        }
        for answer in [
            ResponseTemplate::new(404),
            ResponseTemplate::new(500),
            ResponseTemplate::new(200).set_body_raw("{\"version\": ", "application/json"),
        ] {
            let (_server, url) = serving(answer).await;
            let failure = check(app.handle(), url).await.err().unwrap();
            assert_eq!(failure, Why::Network.into());
        }
    }

    #[tokio::test]
    async fn a_download_without_a_valid_signature_is_refused() {
        let app = app();
        let files = MockServer::start().await;
        Mock::given(matchers::path("/file"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![7; 1000]))
            .mount(&files)
            .await;
        let mut seen = (0, None);
        let (_server, url) = serving(latest("0.2.0", &format!("{}/file", files.uri()))).await;
        let release = check(app.handle(), url).await.unwrap().unwrap();
        let refused = release.download(|n, total| seen = (n, total)).await;
        assert_eq!(refused, Err(Why::Signature.into()));
        assert_eq!(seen, (1000, Some(1000)));

        let (_server, url) = serving(latest("0.2.0", &format!("{}/gone", files.uri()))).await;
        let release = check(app.handle(), url).await.unwrap().unwrap();
        assert_eq!(release.download(|_, _| {}).await, Err(Why::Network.into()));
    }
}
