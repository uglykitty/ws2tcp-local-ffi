use std::{
    ffi::{CStr, CString, c_char},
    path::PathBuf,
    sync::{Mutex, Once, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tokio::{runtime::Runtime, sync::oneshot};
use tracing::{Event, Subscriber};
use tracing_subscriber::{
    EnvFilter, Layer, Registry, layer::Context as LayerContext, prelude::*, registry::LookupSpan,
};
use ws2tcp_local_core::{
    AuthMode, DEFAULT_BUFFER_SIZE, DEFAULT_GFWLIST_URLS, DEFAULT_LISTEN,
    DEFAULT_RULE_REFRESH_INTERVAL_SECS, FakeIpFamily, GatewayCheckError, Http3Mode, ProxyMode,
    Settings, UpstreamProxy, http3_unusable_for, resolve_gfwlist_urls, run_proxy_with_updates,
};

#[repr(C)]
pub enum Ws2TcpStatus {
    Stopped = 0,
    Running = 1,
}

/// What kind of failure `ws2tcp_last_error` describes.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ws2TcpErrorKind {
    /// No error.
    None = 0,
    /// Any other error.
    Other = 1,
    /// The gateway rejected the Basic Auth credentials (or needs them and none were given).
    AuthFailed = 2,
    /// The startup check of the gateway failed for another reason: it is unreachable, timed out,
    /// or is not a `ws2tcp-router` with the health check.
    GatewayCheckFailed = 3,
}

/// Why the proxy task ended with an error.
#[derive(Debug)]
struct TaskError {
    kind: Ws2TcpErrorKind,
    message: String,
}

impl std::fmt::Display for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TaskError {}

impl From<anyhow::Error> for TaskError {
    fn from(err: anyhow::Error) -> Self {
        let kind = match err.downcast_ref::<GatewayCheckError>() {
            Some(GatewayCheckError::Unauthorized { .. }) => Ws2TcpErrorKind::AuthFailed,
            Some(GatewayCheckError::Failed(_) | GatewayCheckError::LoginFailed(_)) => {
                Ws2TcpErrorKind::GatewayCheckFailed
            }
            None => Ws2TcpErrorKind::Other,
        };
        Self {
            kind,
            message: format!("{err:#}"),
        }
    }
}

pub struct Ws2TcpHandle {
    runtime: Runtime,
    state: Mutex<State>,
}

type LogCallback = unsafe extern "C" fn(message: *const c_char, user_data: *mut std::ffi::c_void);

struct LogCallbackState {
    callback: Option<LogCallback>,
    user_data: usize,
}

static LOG_CALLBACK: Mutex<LogCallbackState> = Mutex::new(LogCallbackState {
    callback: None,
    user_data: 0,
});
static LOGGING_INIT: Once = Once::new();

struct State {
    learning: Option<ws2tcp_local_core::Learning>,
    report: CString,
    task: Option<tokio::task::JoinHandle<Result<(), TaskError>>>,
    shutdown: Option<oneshot::Sender<()>>,
    mode_updates: Option<tokio::sync::mpsc::UnboundedSender<ProxyMode>>,
    http3_updates: Option<tokio::sync::mpsc::UnboundedSender<Http3Mode>>,
    /// Why HTTP/3 cannot be turned on for the running proxy, if it cannot.
    http3_blocked: Option<&'static str>,
    last_error: CString,
    last_error_kind: Ws2TcpErrorKind,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TunOptions {
    #[cfg(windows)]
    #[serde(default)]
    service: bool,
    address: Option<std::net::Ipv4Addr>,
    address6: Option<std::net::Ipv6Addr>,
    // Accept legacy settings without overriding the TUN defaults.
    #[serde(default, rename = "dns_hijack")]
    _dns_hijack: bool,
    #[serde(default, rename = "fake_ip")]
    _fake_ip: bool,
    #[serde(default)]
    no_http: bool,
}

#[cfg(any(target_os = "linux", windows))]
impl From<TunOptions> for ws2tcp_local_core::TunConfig {
    fn from(options: TunOptions) -> Self {
        let defaults = Self::default();
        Self {
            #[cfg(windows)]
            use_service: options.service,
            address: options.address.unwrap_or(defaults.address),
            address6: options.address6.unwrap_or(defaults.address6),
            enable_http: !options.no_http,
            ..defaults
        }
    }
}

#[derive(Debug, Deserialize)]
struct FfiSettings {
    learning: Option<ws2tcp_local_core::LearningOptions>,
    connect_timeout_secs: Option<u64>,
    tun: Option<TunOptions>,
    listen: Option<std::net::SocketAddr>,
    socks_listen: Option<std::net::SocketAddr>,
    gateway: String,
    basic_auth: Option<String>,
    buffer_size: Option<usize>,
    log_level: Option<String>,
    custom_domain_rules: Option<PathBuf>,
    rule_refresh_interval_secs: Option<u64>,
    /// Where to download the gfwlist from in auto proxy mode, tried in order until one works.
    /// The list replaces the built-in one (`ws2tcp_default_gfwlist_urls`): the built-in URLs are
    /// not tried after it. Missing, empty or only blank entries: the built-in list.
    gfwlist_urls: Option<Vec<String>>,
    /// Address families synthesized for proxied names: `"dual"` (the default), `"ipv4"` or
    /// `"ipv6"`. The legacy key `"dns_family"` is accepted as an alias. Direct DNS queries
    /// always pass through unchanged. Missing: `"dual"`.
    #[serde(alias = "dns_family")]
    fake_ip_family: Option<FakeIpFamily>,
    proxy_mode: Option<ProxyMode>,
    insecure: Option<bool>,
    /// How gateway tunnels use HTTP/3 (WebSocket over QUIC, RFC 9220): `"off"` (default), `"on"`
    /// (HTTP/3 first, falling back to HTTP/1.1 over TCP; ignored for a `ws://` gateway or with an
    /// upstream proxy, which cannot carry QUIC) or `"only"` (no fallback: when HTTP/3 does not
    /// work, tunnels fail, and `ws2tcp_start` refuses a `ws://` gateway or an `upstream_proxy`).
    /// `true` and `false` also work, as `"on"` and `"off"`.
    http3: Option<Http3Mode>,
    /// How to authenticate to the gateway, one method at a time: `"token"` (default) sends no
    /// health check, logs in once for a short-lived access token and needs a gateway with token
    /// authentication; `"basic"` (kept for compatibility, being phased out) is a health check,
    /// then Basic Auth on every connection. Without `basic_auth` there is nothing to log in
    /// with, and the gateway is used anonymously after a health check.
    auth_mode: Option<AuthMode>,
    /// A proxy server that all outgoing connections go through (to the gateway, direct
    /// requests and rule list downloads): `http://`, `socks5h://` (the proxy resolves
    /// hostnames) or `socks5://` (hostnames are resolved locally), optionally with
    /// `user:pass@` credentials. Missing or blank: no proxy.
    upstream_proxy: Option<String>,
    /// Extra headers for the gateway websocket handshake, e.g.
    /// `{"User-Agent": "ws2tcp-local-qt/0.3.1"}`. A default `User-Agent` of
    /// `ws2tcp-local-ffi/<version>` is sent unless overridden here.
    headers: Option<std::collections::BTreeMap<String, String>>,
}

#[unsafe(no_mangle)]
pub extern "C" fn ws2tcp_handle_new() -> *mut Ws2TcpHandle {
    match Runtime::new() {
        Ok(runtime) => Box::into_raw(Box::new(Ws2TcpHandle {
            runtime,
            state: Mutex::new(State {
                learning: None,
                report: empty_c_string(),
                task: None,
                shutdown: None,
                mode_updates: None,
                http3_updates: None,
                http3_blocked: None,
                last_error: empty_c_string(),
                last_error_kind: Ws2TcpErrorKind::None,
            }),
        })),
        Err(_) => std::ptr::null_mut(),
    }
}

/// # Safety
/// Pass null or a live handle from ws2tcp_handle_new exactly once. No calls may be in flight.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ws2tcp_handle_free(handle: *mut Ws2TcpHandle) {
    if handle.is_null() {
        return;
    }

    let mut handle = unsafe { Box::from_raw(handle) };
    let _ = stop_handle(&mut handle);
}

/// # Safety
/// Keep the callback and user data valid across worker threads until replaced.
/// The optional log level must be a readable NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ws2tcp_set_log_callback(
    callback: Option<LogCallback>,
    user_data: *mut std::ffi::c_void,
    log_level: *const c_char,
) -> i32 {
    {
        let mut state = LOG_CALLBACK.lock().unwrap_or_else(|err| err.into_inner());
        state.callback = callback;
        state.user_data = user_data as usize;
    }

    let log_level = match optional_c_str(log_level) {
        Ok(value) => value,
        Err(err) => return ffi_error_without_handle(err),
    };
    let result = init_callback_logging(log_level.as_deref());
    emit_log("ws2tcp-local log callback installed");
    result
}

/// # Safety
/// Pass null or a live handle with exclusive access for the duration of this call.
/// The string argument must be readable and NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ws2tcp_start(
    handle: *mut Ws2TcpHandle,
    config_json: *const c_char,
) -> i32 {
    let handle = match unsafe { handle.as_mut() } {
        Some(handle) => handle,
        None => return WS2TCP_ERROR_NULL_HANDLE,
    };

    if is_running(handle) {
        let mut state = lock_state(handle);
        state.last_error = c_string_lossy("proxy is already running");
        state.last_error_kind = Ws2TcpErrorKind::Other;
        return WS2TCP_ERROR_ALREADY_RUNNING;
    }

    match start_handle(handle, config_json) {
        Ok(()) => WS2TCP_OK,
        Err(err) => {
            set_last_error(handle, err);
            WS2TCP_ERROR_RUNTIME
        }
    }
}

/// # Safety
/// Pass null or a live handle with exclusive access for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ws2tcp_stop(handle: *mut Ws2TcpHandle) -> i32 {
    let handle = match unsafe { handle.as_mut() } {
        Some(handle) => handle,
        None => return WS2TCP_ERROR_NULL_HANDLE,
    };

    match stop_handle(handle) {
        Ok(()) => WS2TCP_OK,
        Err(err) => {
            set_last_error(handle, err);
            WS2TCP_ERROR_RUNTIME
        }
    }
}

/// Return a UTF-8 report owned by the handle, or null and set the last error.
///
/// # Safety
/// Use a live handle and a NUL-terminated action. Serialize calls on this handle
/// and copy the result before requesting another report or stopping the proxy.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ws2tcp_learning_report(
    handle: *mut Ws2TcpHandle,
    action: *const c_char,
) -> *const c_char {
    let Some(handle) = (unsafe { handle.as_ref() }) else {
        return std::ptr::null();
    };
    let result = required_c_str(action).and_then(|action| {
        let learning = lock_state(handle)
            .learning
            .clone()
            .context("learning is disabled or the proxy is stopped")?;
        learning.report(&action)
    });
    match result {
        Ok(text) => {
            let mut state = lock_state(handle);
            state.report = c_string_lossy(text);
            state.report.as_ptr()
        }
        Err(error) => {
            set_last_error(handle, error);
            std::ptr::null()
        }
    }
}

/// # Safety
/// Pass null or a live handle with exclusive access for the duration of this call.
/// The string argument must be readable and NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ws2tcp_set_proxy_mode(
    handle: *mut Ws2TcpHandle,
    proxy_mode: *const c_char,
) -> i32 {
    let handle = match unsafe { handle.as_mut() } {
        Some(handle) => handle,
        None => return WS2TCP_ERROR_NULL_HANDLE,
    };
    let result = required_c_str(proxy_mode)
        .and_then(|value| parse_proxy_mode(&value))
        .and_then(|mode| {
            let state = lock_state(handle);
            let sender = state
                .mode_updates
                .as_ref()
                .context("proxy is not running")?;
            sender
                .send(mode)
                .context("proxy mode update channel is closed")
        });
    match result {
        Ok(()) => WS2TCP_OK,
        Err(err) => {
            set_last_error(handle, err);
            WS2TCP_ERROR_RUNTIME
        }
    }
}

/// Change how tunnels use HTTP/3 while the proxy runs: "off", "on" (HTTP/3 first, TCP as the
/// fallback) or "only". It applies to tunnels opened afterwards, and "on" and "only" are refused
/// when the gateway is not a wss:// URL or an upstream proxy is set.
/// # Safety
/// Pass null or a live handle with exclusive access for the duration of this call.
/// The string argument must be readable and NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ws2tcp_set_http3_mode(
    handle: *mut Ws2TcpHandle,
    http3_mode: *const c_char,
) -> i32 {
    let handle = match unsafe { handle.as_mut() } {
        Some(handle) => handle,
        None => return WS2TCP_ERROR_NULL_HANDLE,
    };
    let result = required_c_str(http3_mode)
        .and_then(|value| parse_http3_mode(&value))
        .and_then(|mode| {
            let state = lock_state(handle);
            let sender = state
                .http3_updates
                .as_ref()
                .context("proxy is not running")?;
            if let Some(reason) = state.http3_blocked
                && mode != Http3Mode::Off
            {
                bail!("HTTP/3 cannot be used because {reason}");
            }
            sender
                .send(mode)
                .context("HTTP/3 mode update channel is closed")
        });
    match result {
        Ok(()) => WS2TCP_OK,
        Err(err) => {
            set_last_error(handle, err);
            WS2TCP_ERROR_RUNTIME
        }
    }
}

/// # Safety
/// Pass null or a live handle with exclusive access for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ws2tcp_status(handle: *mut Ws2TcpHandle) -> Ws2TcpStatus {
    let handle = match unsafe { handle.as_mut() } {
        Some(handle) => handle,
        None => return Ws2TcpStatus::Stopped,
    };

    let mut state = lock_state(handle);
    reap_finished_task(handle, &mut state);
    if state.task.is_some() {
        Ws2TcpStatus::Running
    } else {
        Ws2TcpStatus::Stopped
    }
}

/// # Safety
/// Pass null or a live handle with exclusive access for the duration of this call.
/// Copy the borrowed error before making another call on the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ws2tcp_last_error(handle: *mut Ws2TcpHandle) -> *const c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(handle) => handle,
        None => return c"null handle".as_ptr(),
    };

    lock_state(handle).last_error.as_ptr()
}

/// The built-in gfwlist URLs, one per line, in the order they are tried. The string is static:
/// it stays valid for the life of the process and must not be freed.
#[unsafe(no_mangle)]
pub extern "C" fn ws2tcp_default_gfwlist_urls() -> *const c_char {
    static URLS: OnceLock<CString> = OnceLock::new();
    URLS.get_or_init(|| c_string_lossy(DEFAULT_GFWLIST_URLS.join("\n")))
        .as_ptr()
}

/// The kind of the error `ws2tcp_last_error` describes. The proxy starts asynchronously, so a
/// failed startup check of the gateway shows up here once `ws2tcp_status` reports it stopped.
/// # Safety
/// Pass null or a live handle with exclusive access for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ws2tcp_last_error_kind(handle: *mut Ws2TcpHandle) -> Ws2TcpErrorKind {
    match unsafe { handle.as_mut() } {
        Some(handle) => lock_state(handle).last_error_kind,
        None => Ws2TcpErrorKind::Other,
    }
}

const WS2TCP_OK: i32 = 0;
const WS2TCP_ERROR_NULL_HANDLE: i32 = 1;
const WS2TCP_ERROR_INVALID_ARGUMENT: i32 = 2;
const WS2TCP_ERROR_ALREADY_RUNNING: i32 = 3;
const WS2TCP_ERROR_RUNTIME: i32 = 4;

fn start_handle(handle: &mut Ws2TcpHandle, config_json: *const c_char) -> Result<()> {
    let json = required_c_str(config_json).context("config_json is required")?;
    let (settings, tun) = parse_config(&json)?;
    emit_log(&format!(
        "starting proxy listen={} gateway={} proxy_mode={:?}",
        settings.listen, settings.gateway, settings.proxy_mode
    ));

    let mut state = lock_state(handle);
    reap_finished_task(handle, &mut state);
    if state.task.is_some() {
        bail!("proxy is already running");
    }

    state.learning = settings.learning.clone();
    let http3_blocked = http3_unusable_for(&settings.gateway, settings.upstream_proxy.is_some());
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (mode_updates_tx, mode_updates_rx) = tokio::sync::mpsc::unbounded_channel();
    let (http3_updates_tx, http3_updates_rx) = tokio::sync::mpsc::unbounded_channel();
    let task = handle.runtime.spawn(async move {
        let shutdown = async {
            let _ = shutdown_rx.await;
        };
        let result = async {
            #[cfg(any(target_os = "linux", windows))]
            if let Some(options) = tun {
                return ws2tcp_local_core::run_proxy_with_tun(
                    settings,
                    options.into(),
                    shutdown,
                    mode_updates_rx,
                    http3_updates_rx,
                )
                .await;
            }
            run_proxy_with_updates(settings, shutdown, mode_updates_rx, http3_updates_rx).await
        }
        .await
        .map_err(TaskError::from);
        match &result {
            Ok(()) => emit_log("proxy task stopped"),
            Err(err) => emit_log(&format!("proxy task failed: {err}")),
        }
        result
    });

    state.shutdown = Some(shutdown_tx);
    state.mode_updates = Some(mode_updates_tx);
    state.http3_updates = Some(http3_updates_tx);
    state.http3_blocked = http3_blocked;
    state.task = Some(task);
    state.last_error = empty_c_string();
    state.last_error_kind = Ws2TcpErrorKind::None;
    Ok(())
}

fn stop_handle(handle: &mut Ws2TcpHandle) -> Result<()> {
    let task = {
        let mut state = lock_state(handle);
        if let Some(shutdown) = state.shutdown.take() {
            emit_log("stopping proxy");
            let _ = shutdown.send(());
        }
        state.learning = None;
        state.report = empty_c_string();
        state.mode_updates = None;
        state.http3_updates = None;
        state.task.take()
    };

    if let Some(task) = task {
        match handle.runtime.block_on(task) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err.into()),
            Err(err) => bail!("proxy task join failed: {err}"),
        }
    }

    Ok(())
}

fn reap_finished_task(handle: &Ws2TcpHandle, state: &mut State) {
    let is_finished = state.task.as_ref().is_some_and(|task| task.is_finished());
    if !is_finished {
        return;
    }

    if let Some(task) = state.task.take() {
        state.shutdown = None;
        state.learning = None;
        state.report = empty_c_string();
        state.mode_updates = None;
        state.http3_updates = None;
        match handle.runtime.block_on(task) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                state.last_error = c_string_lossy(&err.message);
                state.last_error_kind = err.kind;
            }
            Err(err) => {
                state.last_error = c_string_lossy(format!("proxy task join failed: {err}"));
                state.last_error_kind = Ws2TcpErrorKind::Other;
            }
        }
    }
}

fn is_running(handle: &Ws2TcpHandle) -> bool {
    let mut state = lock_state(handle);
    reap_finished_task(handle, &mut state);
    state.task.is_some()
}

#[cfg(test)]
fn parse_settings(json: &str) -> Result<Settings> {
    parse_config(json).map(|(settings, _)| settings)
}

fn parse_config(json: &str) -> Result<(Settings, Option<TunOptions>)> {
    let settings: FfiSettings =
        serde_json::from_str(json).context("failed to parse config_json")?;
    if settings.tun.is_some() && !cfg!(any(target_os = "linux", windows)) {
        bail!("TUN is only supported on Linux and Windows");
    }
    let buffer_size = settings.buffer_size.unwrap_or(DEFAULT_BUFFER_SIZE);
    if buffer_size == 0 {
        bail!("buffer_size must be greater than 0");
    }
    let rule_refresh_interval_secs = settings
        .rule_refresh_interval_secs
        .unwrap_or(DEFAULT_RULE_REFRESH_INTERVAL_SECS);
    if rule_refresh_interval_secs == 0 {
        bail!("rule_refresh_interval_secs must be greater than 0");
    }

    let seconds = settings.connect_timeout_secs.unwrap_or(10);
    if seconds == 0 {
        bail!("connect_timeout_secs must be positive");
    }
    let mut result = Settings {
        learning: settings.learning.unwrap_or_default().open(None)?,
        connect_timeout: Duration::from_secs(seconds),
        listen: settings.listen.unwrap_or(
            DEFAULT_LISTEN
                .parse()
                .context("invalid default listen address")?,
        ),
        socks_listen: settings.socks_listen,
        gateway: settings.gateway,
        basic_auth: settings.basic_auth,
        buffer_size,
        log_level: settings.log_level,
        custom_domain_rules: settings.custom_domain_rules,
        rule_refresh_interval: Duration::from_secs(rule_refresh_interval_secs),
        gfwlist_urls: resolve_gfwlist_urls(settings.gfwlist_urls)?,
        fake_ip_family: settings.fake_ip_family.unwrap_or_default(),
        proxy_mode: settings.proxy_mode.unwrap_or(ProxyMode::Global),
        insecure: settings.insecure.unwrap_or(false),
        http3: settings.http3.unwrap_or_default(),
        auth_mode: settings.auth_mode.unwrap_or_default(),
        upstream_proxy: UpstreamProxy::parse_optional(settings.upstream_proxy.as_deref())
            .context("invalid upstream_proxy")?,
        headers: Vec::new(),
    };

    result.add_header(
        "User-Agent",
        &format!("ws2tcp-local-ffi/{}", env!("CARGO_PKG_VERSION")),
    )?;
    for (name, value) in settings.headers.unwrap_or_default() {
        result.add_header(&name, &value)?;
    }

    Ok((result, settings.tun))
}

fn parse_proxy_mode(value: &str) -> Result<ProxyMode> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
        .context("proxy_mode must be global, auto or direct")
}

fn parse_http3_mode(value: &str) -> Result<Http3Mode> {
    match value {
        "off" => Ok(Http3Mode::Off),
        "on" => Ok(Http3Mode::Preferred),
        "only" => Ok(Http3Mode::Only),
        _ => bail!("http3 mode must be off, on or only"),
    }
}

fn lock_state(handle: &Ws2TcpHandle) -> std::sync::MutexGuard<'_, State> {
    handle.state.lock().unwrap_or_else(|err| err.into_inner())
}

fn set_last_error(handle: &Ws2TcpHandle, err: anyhow::Error) {
    let kind = err
        .downcast_ref::<TaskError>()
        .map_or(Ws2TcpErrorKind::Other, |task_error| task_error.kind);
    let mut state = lock_state(handle);
    state.last_error = c_string_lossy(format!("{err:#}"));
    state.last_error_kind = kind;
}

fn required_c_str(ptr: *const c_char) -> Result<String> {
    if ptr.is_null() {
        bail!("null string pointer");
    }

    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map(str::to_owned)
        .context("string pointer is not valid UTF-8")
}

fn optional_c_str(ptr: *const c_char) -> Result<Option<String>> {
    if ptr.is_null() {
        return Ok(None);
    }

    required_c_str(ptr).map(Some)
}

fn ffi_error_without_handle(err: anyhow::Error) -> i32 {
    let _ = err;
    WS2TCP_ERROR_INVALID_ARGUMENT
}

fn init_callback_logging(log_level: Option<&str>) -> i32 {
    let mut init_result = Ok(());
    LOGGING_INIT.call_once(|| {
        let filter = match log_level {
            Some(filter) => filter.to_owned(),
            None => std::env::var("RUST_LOG").unwrap_or_else(|_| "ws2tcp_local=info".to_owned()),
        };
        let subscriber = Registry::default()
            .with(EnvFilter::new(filter))
            .with(CallbackLogLayer);
        init_result = tracing::subscriber::set_global_default(subscriber)
            .map_err(|err| format!("failed to initialize callback logging: {err}"));
    });

    match init_result {
        Ok(()) => WS2TCP_OK,
        Err(_) => WS2TCP_ERROR_RUNTIME,
    }
}

struct CallbackLogLayer;

impl<S> Layer<S> for CallbackLogLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::Id,
        ctx: LayerContext<'_, S>,
    ) {
        if attrs.metadata().name() == "request"
            && let Some(span) = ctx.span(id)
        {
            let mut visitor = LogVisitor::default();
            attrs.record(&mut visitor);
            span.extensions_mut().insert(visitor);
        }
    }

    fn on_record(
        &self,
        id: &tracing::Id,
        values: &tracing::span::Record<'_>,
        ctx: LayerContext<'_, S>,
    ) {
        if let Some(span) = ctx.span(id)
            && let Some(fields) = span.extensions_mut().get_mut::<LogVisitor>()
        {
            values.record(fields);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: LayerContext<'_, S>) {
        let mut visitor = LogVisitor::default();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                if let Some(fields) = span.extensions().get::<LogVisitor>() {
                    visitor.fields.extend_from_slice(&fields.fields);
                }
            }
        }
        event.record(&mut visitor);
        let metadata = event.metadata();
        let message = if visitor.fields.is_empty() {
            format!("{} {}", metadata.level(), metadata.target())
        } else {
            format!(
                "{} {}: {}",
                metadata.level(),
                metadata.target(),
                visitor.fields.join(" ")
            )
        };
        emit_log(&message);
    }
}

#[derive(Default)]
struct LogVisitor {
    fields: Vec<String>,
}

impl tracing::field::Visit for LogVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.record_value(field, value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let value = format!("{value:?}");
        self.record_value(field, value);
    }
}

impl LogVisitor {
    fn record_value(&mut self, field: &tracing::field::Field, value: impl AsRef<str>) {
        if field.name() == "message" {
            self.fields.push(value.as_ref().to_owned());
        } else {
            self.fields
                .push(format!("{}={}", field.name(), value.as_ref()));
        }
    }
}

fn emit_log(message: &str) {
    let c_message = c_string_lossy(message);
    let state = LOG_CALLBACK.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(callback) = state.callback {
        unsafe {
            callback(c_message.as_ptr(), state.user_data as *mut std::ffi::c_void);
        }
    }
}

fn empty_c_string() -> CString {
    c"".to_owned()
}

fn c_string_lossy(value: impl AsRef<str>) -> CString {
    let without_nuls = value.as_ref().replace('\0', "\\0");
    CString::new(without_nuls).unwrap_or_else(|_| empty_c_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::{CStr, CString, c_char},
        sync::Mutex,
    };

    static TEST_LOGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    unsafe extern "C" fn collect_log(message: *const c_char, _user_data: *mut std::ffi::c_void) {
        if message.is_null() {
            return;
        }
        let message = unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned();
        TEST_LOGS
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(message);
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn tun_is_opt_in_and_validates_dns() {
        assert!(
            parse_config(r#"{"gateway":"ws://localhost"}"#)
                .unwrap()
                .1
                .is_none()
        );
        for tun in [r#"{}"#, r#"{"fake_ip":false,"dns_hijack":false}"#] {
            let json = format!(r#"{{"gateway":"ws://localhost","tun":{tun}}}"#);
            let (_, options) = parse_config(&json).unwrap();
            let config: ws2tcp_local_core::TunConfig = options.unwrap().into();
            assert!(config.fake_ip && config.dns_hijack && config.enable_http);
        }
        assert!(
            parse_config(r#"{"gateway":"ws://localhost","tun":{"dns_upstream":"127.0.0.1:53"}}"#)
                .is_err()
        );
        let (_, options) =
            parse_config(r#"{"gateway":"ws://localhost","tun":{"no_http":true}}"#).unwrap();
        let config: ws2tcp_local_core::TunConfig = options.unwrap().into();
        assert!(config.fake_ip && !config.enable_http);
        assert!(config.dns_hijack);
    }

    #[test]
    fn parses_minimal_settings_with_defaults() {
        let settings = parse_settings(r#"{"gateway":"ws://127.0.0.1:8000"}"#).unwrap();

        assert_eq!(settings.listen.to_string(), DEFAULT_LISTEN);
        assert_eq!(settings.gateway, "ws://127.0.0.1:8000");
        assert_eq!(settings.buffer_size, DEFAULT_BUFFER_SIZE);
        assert_eq!(settings.proxy_mode, ProxyMode::Global);
        assert_eq!(settings.fake_ip_family, FakeIpFamily::Dual);
        assert!(!settings.insecure);
        assert_eq!(settings.auth_mode, AuthMode::Token);
    }

    #[test]
    fn parses_the_auth_mode() {
        let parse = |json: &str| parse_settings(json);

        let settings = parse(r#"{"gateway":"ws://127.0.0.1:8000","auth_mode":"token"}"#).unwrap();
        assert_eq!(settings.auth_mode, AuthMode::Token);
        let settings = parse(r#"{"gateway":"ws://127.0.0.1:8000","auth_mode":"basic"}"#).unwrap();
        assert_eq!(settings.auth_mode, AuthMode::Basic);
        assert!(parse(r#"{"gateway":"ws://127.0.0.1:8000","auth_mode":"both"}"#).is_err());
    }

    #[test]
    fn direct_timeout_and_learning_reports() {
        assert_eq!(parse_proxy_mode("direct").unwrap(), ProxyMode::Direct);
        assert!(
            parse_settings(r#"{"gateway":"ws://localhost","connect_timeout_secs":0}"#).is_err()
        );
        let path = std::env::temp_dir().join(format!("ffi-learning-{}.json", std::process::id()));
        let json = serde_json::json!({"gateway":"ws://127.0.0.1:1","listen":"127.0.0.1:0","proxy_mode":"direct","connect_timeout_secs":6,
        "learning":{"enabled":true,"file":path}});
        let config = CString::new(json.to_string()).unwrap();
        assert_eq!(
            parse_settings(config.to_str().unwrap())
                .unwrap()
                .connect_timeout,
            Duration::from_secs(6)
        );
        unsafe {
            let h = ws2tcp_handle_new();
            assert!(!h.is_null());
            assert!(ws2tcp_learning_report(h, c"stats".as_ptr()).is_null());
            assert_eq!(ws2tcp_start(h, config.as_ptr()), WS2TCP_OK);
            let report = ws2tcp_learning_report(h, c"stats".as_ptr());
            assert!(!report.is_null());
            assert!(
                CStr::from_ptr(report)
                    .to_str()
                    .unwrap()
                    .contains("candidates=0")
            );
            assert!(!ws2tcp_learning_report(h, c"clear".as_ptr()).is_null());
            assert_eq!(ws2tcp_stop(h), WS2TCP_OK);
            ws2tcp_handle_free(h);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn parses_fake_ip_family() {
        let parse = |json: &str| parse_settings(json).map(|settings| settings.fake_ip_family);

        assert_eq!(
            parse(r#"{"gateway":"ws://127.0.0.1:8000"}"#).unwrap(),
            FakeIpFamily::Dual
        );
        for (key, value, family) in [
            ("fake_ip_family", "dual", FakeIpFamily::Dual),
            ("fake_ip_family", "ipv4", FakeIpFamily::Ipv4),
            ("fake_ip_family", "ipv6", FakeIpFamily::Ipv6),
            ("dns_family", "ipv6", FakeIpFamily::Ipv6),
        ] {
            let json = format!(r#"{{"gateway":"ws://127.0.0.1:8000","{key}":"{value}"}}"#);
            assert_eq!(parse(&json).unwrap(), family, "{json}");
        }
        assert!(parse(r#"{"gateway":"ws://127.0.0.1:8000","fake_ip_family":"both"}"#).is_err());
    }

    #[test]
    fn parses_http3() {
        let parse = |json: &str| parse_settings(json).map(|settings| settings.http3);

        assert_eq!(
            parse(r#"{"gateway":"wss://127.0.0.1:8000"}"#).unwrap(),
            Http3Mode::Off
        );
        for (value, mode) in [
            (r#""off""#, Http3Mode::Off),
            (r#""on""#, Http3Mode::Preferred),
            (r#""only""#, Http3Mode::Only),
            ("true", Http3Mode::Preferred),
            ("false", Http3Mode::Off),
        ] {
            let json = format!(r#"{{"gateway":"wss://127.0.0.1:8000","http3":{value}}}"#);
            assert_eq!(parse(&json).unwrap(), mode, "{json}");
        }
        assert!(parse(r#"{"gateway":"wss://127.0.0.1:8000","http3":"yes"}"#).is_err());
        assert!(parse(r#"{"gateway":"wss://127.0.0.1:8000","http3":1}"#).is_err());
    }

    #[test]
    fn http3_only_with_a_ws_gateway_stops_the_start() {
        let handle = ws2tcp_handle_new();
        let config =
            CString::new(r#"{"gateway":"ws://127.0.0.1:1","listen":"127.0.0.1:0","http3":"only"}"#)
                .unwrap();
        // The refusal comes from the proxy task, so the start itself succeeds and the handle
        // stops with an error.
        assert_eq!(unsafe { ws2tcp_start(handle, config.as_ptr()) }, 0);
        let (_, message) = wait_until_stopped(handle);
        assert!(message.contains("HTTP/3 only"), "{message}");
        unsafe { ws2tcp_handle_free(handle) };
    }

    #[test]
    fn parses_the_upstream_proxy() {
        let parse = |json: &str| parse_settings(json);

        let settings = parse(r#"{"gateway":"ws://127.0.0.1:8000"}"#).unwrap();
        assert!(settings.upstream_proxy.is_none());
        let settings = parse(r#"{"gateway":"ws://127.0.0.1:8000","upstream_proxy":""}"#).unwrap();
        assert!(settings.upstream_proxy.is_none());
        let settings = parse(
            r#"{"gateway":"ws://127.0.0.1:8000","upstream_proxy":"socks5h://u:secret@127.0.0.1:1080"}"#,
        )
        .unwrap();
        assert_eq!(
            settings.upstream_proxy.unwrap().to_string(),
            "socks5h://127.0.0.1:1080"
        );
        let err =
            parse(r#"{"gateway":"ws://127.0.0.1:8000","upstream_proxy":"ftp://h:1"}"#).unwrap_err();
        assert!(format!("{err:#}").contains("scheme must be"), "{err:#}");
    }

    #[test]
    fn parses_the_gfwlist_urls() {
        let parse = |json: &str| parse_settings(json).map(|settings| settings.gfwlist_urls);

        assert_eq!(
            parse(r#"{"gateway":"ws://127.0.0.1:8000"}"#).unwrap(),
            DEFAULT_GFWLIST_URLS
        );
        assert_eq!(
            parse(r#"{"gateway":"ws://127.0.0.1:8000","gfwlist_urls":[" "]}"#).unwrap(),
            DEFAULT_GFWLIST_URLS
        );
        assert_eq!(
            parse(r#"{"gateway":"ws://127.0.0.1:8000","gfwlist_urls":["https://a.example/g"]}"#)
                .unwrap(),
            ["https://a.example/g"]
        );
        let err =
            parse(r#"{"gateway":"ws://127.0.0.1:8000","gfwlist_urls":["ftp://a/g"]}"#).unwrap_err();
        assert!(
            format!("{err:#}").contains("invalid gfwlist URL"),
            "{err:#}"
        );
    }

    #[test]
    fn default_gfwlist_urls_are_one_per_line() {
        let urls = unsafe { CStr::from_ptr(ws2tcp_default_gfwlist_urls()) }
            .to_str()
            .unwrap();
        assert_eq!(urls.lines().collect::<Vec<_>>(), DEFAULT_GFWLIST_URLS);
    }

    #[test]
    fn rejects_zero_buffer_size() {
        let err =
            parse_settings(r#"{"gateway":"ws://127.0.0.1:8000","buffer_size":0}"#).unwrap_err();

        assert!(err.to_string().contains("buffer_size"));
    }

    const GOOD_AUTH: &str = "Basic YWxpY2U6c2VjcmV0"; // alice:secret

    static HEALTH_CHECKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Serves the ws2tcp-router health check on a random local port, on a thread of its own, and
    /// returns its `ws://` URL. Requests without `GOOD_AUTH` get `401 Unauthorized`.
    fn spawn_fake_gateway() -> String {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::{
            Message,
            handshake::server::{ErrorResponse, Request, Response},
            http::{HeaderValue, StatusCode},
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();

        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    tokio::spawn(async move {
                        #[allow(clippy::result_large_err)]
                        let handshake = tokio_tungstenite::accept_hdr_async(
                            stream,
                            |request: &Request, mut response: Response| {
                                let authorized = request
                                    .headers()
                                    .get("authorization")
                                    .is_some_and(|value| value == GOOD_AUTH);
                                if authorized {
                                    response.headers_mut().insert(
                                        "x-ws2tcp-token",
                                        HeaderValue::from_static("test-token"),
                                    );
                                    Ok(response)
                                } else {
                                    let mut error = ErrorResponse::new(Some(
                                        "authentication required".to_owned(),
                                    ));
                                    *error.status_mut() = StatusCode::UNAUTHORIZED;
                                    Err(error)
                                }
                            },
                        )
                        .await;
                        if let Ok(mut websocket) = handshake {
                            let text = "ok: ws2tcp-router test is available";
                            let _ = websocket.send(Message::Text(text.into())).await;
                            HEALTH_CHECKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    });
                }
            });
        });

        format!("ws://{addr}")
    }

    fn start(handle: *mut Ws2TcpHandle, gateway: &str, basic_auth: Option<&str>) -> i32 {
        // The fake gateway only knows the health check, which is the basic mode.
        let mut config = serde_json::json!({
            "listen": "127.0.0.1:0",
            "gateway": gateway,
            "proxy_mode": "global",
            "auth_mode": "basic",
        });
        if let Some(basic_auth) = basic_auth {
            config["basic_auth"] = basic_auth.into();
        }
        let config = CString::new(config.to_string()).unwrap();
        unsafe { ws2tcp_start(handle, config.as_ptr()) }
    }

    /// Waits until the proxy task has ended (the startup check failed) and returns the error.
    fn wait_until_stopped(handle: *mut Ws2TcpHandle) -> (Ws2TcpErrorKind, String) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while matches!(unsafe { ws2tcp_status(handle) }, Ws2TcpStatus::Running) {
            assert!(
                std::time::Instant::now() < deadline,
                "proxy did not stop in time"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let message = unsafe { CStr::from_ptr(ws2tcp_last_error(handle)) }
            .to_string_lossy()
            .into_owned();
        (unsafe { ws2tcp_last_error_kind(handle) }, message)
    }

    #[test]
    fn ffi_start_stop_lifecycle() {
        TEST_LOGS
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear();
        assert_eq!(
            unsafe {
                ws2tcp_set_log_callback(
                    Some(collect_log),
                    std::ptr::null_mut(),
                    c"ws2tcp_local=info,ws2tcp_local_ffi=info".as_ptr(),
                )
            },
            WS2TCP_OK
        );

        let gateway = spawn_fake_gateway();
        let checks_before = HEALTH_CHECKS.load(std::sync::atomic::Ordering::SeqCst);
        let handle = ws2tcp_handle_new();
        assert!(!handle.is_null());

        assert_eq!(start(handle, &gateway, Some("alice:secret")), WS2TCP_OK);
        assert!(matches!(
            unsafe { ws2tcp_status(handle) },
            Ws2TcpStatus::Running
        ));

        // Once the gateway has answered the startup check, the proxy keeps running.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while HEALTH_CHECKS.load(std::sync::atomic::Ordering::SeqCst) == checks_before {
            assert!(std::time::Instant::now() < deadline, "no health check");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(200));
        assert!(matches!(
            unsafe { ws2tcp_status(handle) },
            Ws2TcpStatus::Running
        ));
        assert_eq!(
            unsafe { ws2tcp_set_proxy_mode(handle, c"global".as_ptr()) },
            WS2TCP_OK
        );
        // The test gateway is ws://, which HTTP/3 cannot use; turning it off is always fine.
        assert_eq!(
            unsafe { ws2tcp_set_http3_mode(handle, c"off".as_ptr()) },
            WS2TCP_OK
        );
        assert_eq!(unsafe { ws2tcp_stop(handle) }, WS2TCP_OK);
        assert!(matches!(
            unsafe { ws2tcp_status(handle) },
            Ws2TcpStatus::Stopped
        ));
        assert_eq!(
            unsafe { ws2tcp_last_error_kind(handle) },
            Ws2TcpErrorKind::None
        );
        // Stopped: nothing to change.
        assert_eq!(
            unsafe { ws2tcp_set_http3_mode(handle, c"off".as_ptr()) },
            WS2TCP_ERROR_RUNTIME
        );

        unsafe { ws2tcp_handle_free(handle) };

        let logs = TEST_LOGS.lock().unwrap_or_else(|err| err.into_inner());
        assert!(
            logs.iter()
                .any(|line| line.contains("starting proxy listen=127.0.0.1:0")),
            "logs did not contain startup line: {logs:?}"
        );
    }

    #[test]
    fn wrong_credentials_stop_the_proxy_with_auth_failed() {
        let gateway = spawn_fake_gateway();
        let handle = ws2tcp_handle_new();

        assert_eq!(start(handle, &gateway, Some("alice:wrong")), WS2TCP_OK);
        let (kind, message) = wait_until_stopped(handle);

        assert_eq!(kind, Ws2TcpErrorKind::AuthFailed);
        assert!(
            message.contains("rejected the Basic Auth credentials"),
            "{message}"
        );
        // The failure was reported once; stopping afterwards is not an error.
        assert_eq!(unsafe { ws2tcp_stop(handle) }, WS2TCP_OK);
        unsafe { ws2tcp_handle_free(handle) };
    }

    #[test]
    fn without_credentials_the_proxy_starts_without_checking_the_gateway() {
        // Authentication is not enabled on the client: nothing is sent at startup, so a gateway
        // that would want credentials is not asked, and the proxy runs.
        let gateway = spawn_fake_gateway();
        let handle = ws2tcp_handle_new();

        assert_eq!(start(handle, &gateway, None), WS2TCP_OK);
        std::thread::sleep(Duration::from_millis(300));

        assert!(matches!(
            unsafe { ws2tcp_status(handle) },
            Ws2TcpStatus::Running
        ));
        assert_eq!(
            unsafe { ws2tcp_last_error_kind(handle) },
            Ws2TcpErrorKind::None
        );
        assert_eq!(unsafe { ws2tcp_stop(handle) }, WS2TCP_OK);
        unsafe { ws2tcp_handle_free(handle) };
    }

    #[test]
    fn unreachable_gateway_stops_the_proxy_with_gateway_check_failed() {
        let handle = ws2tcp_handle_new();

        // Basic mode with credentials is the one that sends a health check.
        assert_eq!(
            start(handle, "ws://127.0.0.1:1", Some("alice:secret")),
            WS2TCP_OK
        );
        let (kind, message) = wait_until_stopped(handle);

        assert_eq!(kind, Ws2TcpErrorKind::GatewayCheckFailed);
        assert!(message.contains("health check failed"), "{message}");
        unsafe { ws2tcp_handle_free(handle) };
    }

    #[test]
    fn the_gateway_is_reached_through_the_upstream_proxy_or_not_at_all() {
        let handle = ws2tcp_handle_new();
        // The gateway itself is reachable, so a failure can only come from the proxy that
        // nothing listens on: the health check does not bypass it.
        let gateway = spawn_fake_gateway();
        let config = serde_json::json!({
            "listen": "127.0.0.1:0",
            "gateway": gateway,
            "basic_auth": "alice:secret",
            "proxy_mode": "global",
            "auth_mode": "basic",
            "upstream_proxy": "socks5h://user:hunter2@127.0.0.1:1",
        });
        let config = CString::new(config.to_string()).unwrap();

        assert_eq!(unsafe { ws2tcp_start(handle, config.as_ptr()) }, WS2TCP_OK);
        let (kind, message) = wait_until_stopped(handle);

        assert_eq!(kind, Ws2TcpErrorKind::GatewayCheckFailed);
        assert!(message.contains("socks5h://127.0.0.1:1"), "{message}");
        assert!(!message.contains("hunter2"), "{message}");
        unsafe { ws2tcp_handle_free(handle) };
    }

    #[test]
    fn an_invalid_upstream_proxy_is_refused_at_start() {
        let handle = ws2tcp_handle_new();
        let config = CString::new(
            serde_json::json!({
                "gateway": "ws://127.0.0.1:8000",
                "upstream_proxy": "ftp://127.0.0.1:21",
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(
            unsafe { ws2tcp_start(handle, config.as_ptr()) },
            WS2TCP_ERROR_RUNTIME
        );
        let message = unsafe { CStr::from_ptr(ws2tcp_last_error(handle)) }
            .to_string_lossy()
            .into_owned();
        assert!(message.contains("upstream_proxy"), "{message}");
        unsafe { ws2tcp_handle_free(handle) };
    }

    #[test]
    fn a_failed_token_login_is_a_gateway_check_failure_without_a_health_check() {
        let handle = ws2tcp_handle_new();
        let config = serde_json::json!({
            "listen": "127.0.0.1:0",
            "gateway": "ws://127.0.0.1:1",
            "basic_auth": "alice:secret",
            "proxy_mode": "global",
            "auth_mode": "token",
        });
        let config = CString::new(config.to_string()).unwrap();

        assert_eq!(unsafe { ws2tcp_start(handle, config.as_ptr()) }, WS2TCP_OK);
        let (kind, message) = wait_until_stopped(handle);

        assert_eq!(kind, Ws2TcpErrorKind::GatewayCheckFailed);
        assert!(message.contains("token login failed"), "{message}");
        assert!(!message.contains("health check failed"), "{message}");
        unsafe { ws2tcp_handle_free(handle) };
    }

    #[test]
    fn the_default_mode_without_credentials_goes_straight_to_the_proxy() {
        let handle = ws2tcp_handle_new();
        // The default mode is token, and there are no credentials: nothing to log in with, so
        // nothing is sent at startup, not even to a gateway that cannot be reached.
        let config = serde_json::json!({
            "listen": "127.0.0.1:0",
            "gateway": "ws://127.0.0.1:1",
            "proxy_mode": "global",
        });
        let config = CString::new(config.to_string()).unwrap();

        assert_eq!(unsafe { ws2tcp_start(handle, config.as_ptr()) }, WS2TCP_OK);
        std::thread::sleep(Duration::from_millis(300));

        assert!(matches!(
            unsafe { ws2tcp_status(handle) },
            Ws2TcpStatus::Running
        ));
        assert_eq!(unsafe { ws2tcp_stop(handle) }, WS2TCP_OK);
        unsafe { ws2tcp_handle_free(handle) };
    }

    #[test]
    fn error_kind_of_a_null_handle_is_other() {
        assert_eq!(
            unsafe { ws2tcp_last_error_kind(std::ptr::null_mut()) },
            Ws2TcpErrorKind::Other
        );
    }
}
