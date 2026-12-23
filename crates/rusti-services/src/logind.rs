//! `systemd-logind` inhibitors (Caffeine & Lid-Awake), sleep-resume notifications, and session actions.

use std::future::{Future, poll_fn};
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::time::{Duration, Instant};

use rusti_umbriel::UmbrielAction;
use tokio::sync::watch;
use zbus::AsyncDrop;
use zbus::export::futures_core::stream::Stream;

use crate::{InhibitorState, ServiceEvent, SessionAction};

/// `who` identifier passed to `org.freedesktop.login1.Manager::Inhibit`.
pub const INHIBIT_WHO: &str = "rusti";

/// `mode` argument passed to `org.freedesktop.login1.Manager::Inhibit`.
pub const INHIBIT_MODE_BLOCK: &str = "block";

/// `what` argument used by the Caffeine inhibitor.
pub const CAFFEINE_WHAT: &str = "idle";

/// Human-readable reason used by the Caffeine inhibitor.
pub const CAFFEINE_WHY: &str = "Caffeine";

/// `what` argument used by the Lid-Awake inhibitor.
pub const LID_AWAKE_WHAT: &str = "handle-lid-switch:sleep";

/// Human-readable reason used by the Lid-Awake inhibitor.
pub const LID_AWAKE_WHY: &str = "Lid awake";

const STREAM_DROP_TIMEOUT: Duration = Duration::from_millis(100);

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait LogindManager {
    #[zbus(name = "Inhibit")]
    fn inhibit(&self, what: &str, who: &str, why: &str, mode: &str) -> zbus::Result<zbus::OwnedFd>;

    #[zbus(name = "Suspend")]
    fn suspend(&self, interactive: bool) -> zbus::Result<()>;

    #[zbus(name = "Reboot")]
    fn reboot(&self, interactive: bool) -> zbus::Result<()>;

    #[zbus(name = "PowerOff")]
    fn power_off(&self, interactive: bool) -> zbus::Result<()>;

    #[zbus(signal, name = "PrepareForSleep")]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

/// Abstraction over `org.freedesktop.login1.Manager::Inhibit` for testability.
pub trait InhibitBackend: Send + Sync {
    /// Acquires an inhibitor lock and returns the open kernel file descriptor holding it.
    fn inhibit(
        &self,
        what: &'static str,
        who: &'static str,
        why: &'static str,
        mode: &'static str,
    ) -> impl Future<Output = Result<OwnedFd, String>> + Send;
}

/// Live `zbus` backend calling `org.freedesktop.login1.Manager::Inhibit` on the system bus.
#[derive(Debug, Clone)]
pub struct ZbusLogindBackend {
    conn: zbus::Connection,
}

impl ZbusLogindBackend {
    /// Creates a `systemd-logind` backend bound to the given system bus connection.
    #[must_use]
    pub fn new(conn: zbus::Connection) -> Self {
        Self { conn }
    }
}

impl InhibitBackend for ZbusLogindBackend {
    async fn inhibit(
        &self,
        what: &'static str,
        who: &'static str,
        why: &'static str,
        mode: &'static str,
    ) -> Result<OwnedFd, String> {
        let proxy = LogindManagerProxy::new(&self.conn)
            .await
            .map_err(|err| format!("failed to create logind manager proxy: {err}"))?;
        let fd = proxy
            .inhibit(what, who, why, mode)
            .await
            .map_err(|err| format!("logind Inhibit({what}) failed: {err}"))?;
        Ok(OwnedFd::from(fd))
    }
}

/// Owns kernel file descriptors for active Caffeine (`idle`) and Lid-Awake
/// (`handle-lid-switch:sleep`) inhibitors.
///
/// Toggling an inhibitor off drops its [`OwnedFd`] immediately, and dropping the manager
/// releases all held locks automatically.
#[derive(Debug)]
pub struct InhibitorManager<B> {
    backend: B,
    caffeine_fd: Option<OwnedFd>,
    caffeine_until: Option<Instant>,
    lid_awake_fd: Option<OwnedFd>,
}

impl<B> InhibitorManager<B> {
    /// Creates an [`InhibitorManager`] with both inhibitors initially inactive.
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            caffeine_fd: None,
            caffeine_until: None,
            lid_awake_fd: None,
        }
    }

    /// Returns the current active state of both inhibitors.
    #[must_use]
    pub fn state(&self) -> InhibitorState {
        InhibitorState {
            caffeine: self.caffeine_fd.is_some(),
            caffeine_until: self.caffeine_until,
            lid_awake: self.lid_awake_fd.is_some(),
        }
    }
}

impl<B: InhibitBackend> InhibitorManager<B> {
    /// Toggles the Caffeine (`idle`) inhibitor lock.
    ///
    /// Returns `Ok(true)` if activated or `Ok(false)` if deactivated.
    pub async fn toggle_caffeine(&mut self) -> Result<bool, String> {
        self.set_caffeine(self.caffeine_fd.is_none(), None).await
    }

    /// Renew without briefly releasing a held lock. Failed acquisition never arms a timer.
    pub async fn set_caffeine(
        &mut self,
        enabled: bool,
        duration: Option<Duration>,
    ) -> Result<bool, String> {
        if !enabled {
            self.caffeine_fd = None;
            self.caffeine_until = None;
            return Ok(false);
        }
        let until = duration
            .map(|d| {
                Instant::now()
                    .checked_add(d)
                    .ok_or("invalid caffeine duration")
            })
            .transpose()?;
        if self.caffeine_fd.is_none() {
            self.caffeine_fd = Some(
                self.backend
                    .inhibit(CAFFEINE_WHAT, INHIBIT_WHO, CAFFEINE_WHY, INHIBIT_MODE_BLOCK)
                    .await?,
            );
        }
        self.caffeine_until = until;
        Ok(true)
    }

    pub fn expire_caffeine(&mut self, now: Instant) -> bool {
        if self.caffeine_until.is_some_and(|end| end <= now) {
            self.caffeine_fd = None;
            self.caffeine_until = None;
            return true;
        }
        false
    }

    /// Toggles the Lid-Awake (`handle-lid-switch:sleep`) inhibitor lock.
    ///
    /// Returns `Ok(true)` if activated or `Ok(false)` if deactivated.
    pub async fn toggle_lid_awake(&mut self) -> Result<bool, String> {
        if self.lid_awake_fd.take().is_some() {
            tracing::debug!("released logind lid-awake inhibitor");
            return Ok(false);
        }

        let fd = self
            .backend
            .inhibit(
                LID_AWAKE_WHAT,
                INHIBIT_WHO,
                LID_AWAKE_WHY,
                INHIBIT_MODE_BLOCK,
            )
            .await?;
        self.lid_awake_fd = Some(fd);
        tracing::debug!("acquired logind lid-awake inhibitor");
        Ok(true)
    }
}

/// Subscribes to `org.freedesktop.login1.Manager::PrepareForSleep` on `system_conn`
/// and emits [`ServiceEvent::ResumedFromSleep`] whenever `going_to_sleep == false`.
///
/// Degrades cleanly without panicking if `systemd-logind` is unavailable on the bus.
pub async fn run_prepare_for_sleep_watcher(
    system_conn: zbus::Connection,
    tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    if *shutdown.borrow_and_update() {
        return;
    }

    let Some(Ok(proxy)) = run_cancellable(&mut shutdown, LogindManagerProxy::new(&system_conn))
        .await
        .map(|res| {
            res.inspect_err(|err| {
                tracing::warn!(
                    error = %err,
                    "failed to create logind proxy for PrepareForSleep"
                );
            })
        })
    else {
        return;
    };

    let Some(Ok(mut stream)) = run_cancellable(&mut shutdown, proxy.receive_prepare_for_sleep())
        .await
        .map(|res| {
            res.inspect_err(|err| {
                tracing::warn!(
                    error = %err,
                    "failed to subscribe to logind PrepareForSleep"
                );
            })
        })
    else {
        return;
    };

    loop {
        if *shutdown.borrow_and_update() {
            break;
        }

        let Some(maybe_signal) =
            run_cancellable(&mut shutdown, next_stream_item(&mut stream)).await
        else {
            break;
        };
        let Some(signal) = maybe_signal else {
            break;
        };

        match signal.args() {
            Ok(args) if !args.start => {
                tracing::debug!("received logind PrepareForSleep(false); notifying resume");
                match run_cancellable(&mut shutdown, tx.send(ServiceEvent::ResumedFromSleep)).await
                {
                    Some(Ok(())) => {}
                    Some(Err(_)) | None => break,
                }
            }
            Ok(_) => {
                tracing::debug!("received logind PrepareForSleep(true)");
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to decode PrepareForSleep signal");
            }
        }
    }

    let _ = tokio::time::timeout(STREAM_DROP_TIMEOUT, stream.async_drop()).await;
}

async fn run_cancellable<F, T>(shutdown: &mut watch::Receiver<bool>, fut: F) -> Option<T>
where
    F: Future<Output = T>,
{
    tokio::pin!(fut);
    loop {
        if *shutdown.borrow_and_update() {
            return None;
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return None;
                }
            }
            output = &mut fut => return Some(output),
        }
    }
}

async fn next_stream_item<S>(stream: &mut S) -> Option<S::Item>
where
    S: Stream + Unpin,
{
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

/// Executes a Control Center [`SessionAction`].
///
/// - [`SessionAction::Lock`] dispatches [`UmbrielAction::Spawn`] with `lock_command`
///   (rejecting empty or whitespace-only commands).
/// - [`SessionAction::Logout`] dispatches [`UmbrielAction::SessionQuit`].
/// - [`SessionAction::Suspend`], [`SessionAction::Reboot`], and [`SessionAction::PowerOff`]
///   invoke the corresponding non-interactive `org.freedesktop.login1.Manager` method.
pub async fn execute_session_action(
    action: SessionAction,
    system_conn: Option<&zbus::Connection>,
    umbriel_action_tx: &async_channel::Sender<UmbrielAction>,
    lock_command: &str,
) -> Result<(), String> {
    match action {
        SessionAction::Lock => {
            let trimmed = lock_command.trim();
            if trimmed.is_empty() {
                return Err("lock command is empty".to_owned());
            }
            umbriel_action_tx
                .send(UmbrielAction::Spawn {
                    command: trimmed.to_owned(),
                })
                .await
                .map_err(|err| format!("failed to dispatch lock action to compositor: {err}"))
        }
        SessionAction::Logout => umbriel_action_tx
            .send(UmbrielAction::SessionQuit)
            .await
            .map_err(|err| format!("failed to dispatch logout action to compositor: {err}")),
        SessionAction::Suspend | SessionAction::Reboot | SessionAction::PowerOff => {
            let conn =
                system_conn.ok_or_else(|| "system D-Bus connection is unavailable".to_owned())?;
            let proxy = LogindManagerProxy::new(conn)
                .await
                .map_err(|err| format!("failed to create logind manager proxy: {err}"))?;
            match action {
                SessionAction::Suspend => proxy
                    .suspend(false)
                    .await
                    .map_err(|err| format!("logind Suspend failed: {err}")),
                SessionAction::Reboot => proxy
                    .reboot(false)
                    .await
                    .map_err(|err| format!("logind Reboot failed: {err}")),
                SessionAction::PowerOff => proxy
                    .power_off(false)
                    .await
                    .map_err(|err| format!("logind PowerOff failed: {err}")),
                SessionAction::Lock | SessionAction::Logout => Ok(()),
            }
        }
    }
}
