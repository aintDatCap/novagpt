//! Dedicated visible Chrome transport for ChatGPT subagents, backed by the
//! native ChromeDriver/WebDriver lifecycle. Never reads Chrome
//! cookies/credentials; manual challenges are for the user.
mod bridge;
mod browsing;
mod interaction;
pub mod project;
mod project_setup;
pub use bridge::{BridgeError, BrowserBridge, BrowserTab, BrowserTabText};
pub use browsing::{
    BrowsedPage, BrowserConsole, BrowserConsoleEntry, BrowserControl, BrowserInspection,
    BrowserScreenshot, BrowserViewport,
};
pub use interaction::InteractionPacing;
/// Native managed Chrome/ChromeDriver lifecycle. Exposed so the CLI and
/// embedders can install/inspect a verified driver without starting a browser.
pub use novagpt_browser_driver::undetected as managed;
use novagpt_browser_driver::undetected::{
    BackgroundTarget, ChromeDriverStore, DriverChoice, ManagedConfig, UndetectedChrome,
    UpstreamError, WebDriverTab,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};
use thiserror::Error;
use tokio::{
    sync::{Mutex, oneshot},
    time::{Duration, Instant, sleep},
};

const HOME: &str = "https://chatgpt.com/";
const BROWSE_TAB: &str = "browse-main";
const MAX_DEV_EVENTS: usize = 80;
// Match textbox-first discovery, but require a real visible,
// editable element before typing. A matching wrapper is not a composer.
const COMPOSER_SELECTORS: &[&str] = &[
    "#prompt-textarea",
    "[data-testid='prompt-textarea']",
    "[contenteditable='true'][data-lexical-editor='true']",
    "[role='textbox'][contenteditable='true']",
    "textarea",
];
const UI_HELPERS: &str = r#"
    const isVisible = (el) => {
        if (!el) return false;
        const rect = el.getBoundingClientRect();
        if (rect.width <= 0 || rect.height <= 0) return false;
        const style = getComputedStyle(el);
        return style.visibility !== 'hidden' && style.visibility !== 'collapse'
            && style.display !== 'none';
    };
    const findEditor = () => {
        for (const selector of selectors) {
            for (const node of document.querySelectorAll(selector)) {
                // isContentEditable alone can be inherited by a non-editable
                // wrapper; require an explicitly editable node.
                const ownEditor = node.tagName === 'TEXTAREA' ||
                    (node.hasAttribute('contenteditable') && node.isContentEditable);
                const el = ownEditor ? node : node.querySelector('[contenteditable], textarea');
                if (!el || (el.tagName !== 'TEXTAREA' &&
                    !(el.hasAttribute('contenteditable') && el.isContentEditable))) continue;
                if (el.disabled || el.readOnly || el.getAttribute('aria-disabled') === 'true') continue;
                if (isVisible(el)) return el;
            }
        }
        return null;
    };
    const editorText = (el) => el?.tagName === 'TEXTAREA'
        ? el.value : (el?.innerText || '');
    const findSendButton = () => {
        const buttons = document.querySelectorAll('button, [role="button"]');
        for (const button of buttons) {
            if (!isVisible(button) || button.disabled ||
                button.getAttribute('aria-disabled') === 'true') continue;
            const label = (button.getAttribute('aria-label') ||
                button.getAttribute('title') || button.textContent || '').trim();
            if (button.getAttribute('data-testid') === 'send-button' ||
                /^(send|submit|invia)(?: (?:message|prompt|messaggio))?$/i.test(label)) {
                return button;
            }
        }
        return null;
    };
"#;

fn ui_expression(body: &str) -> String {
    let selectors = json!(COMPOSER_SELECTORS);
    format!("(() => {{ const selectors = {selectors}; {UI_HELPERS} {body} }})()")
}
const ASSISTANTS: &str = "[data-message-author-role='assistant']";
const MAX_PROMPT: usize = 80_000;
const MAX_REPLY: usize = 180_000;
const MAX_DIAGNOSTIC_EVENTS: usize = 24;
// An idle tab times out after five minutes. A visibly generating reply is
// allowed a longer but still finite deadline; never replay an uncertain send.
const REPLY_SOFT_TIMEOUT: Duration = Duration::from_secs(300);
const REPLY_ACTIVE_TIMEOUT: Duration = Duration::from_secs(3600);
const REPLY_SETTLE_GRACE: Duration = Duration::from_secs(10);
const REPLY_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

fn reply_timed_out(elapsed: Duration, generating: bool) -> bool {
    elapsed >= REPLY_ACTIVE_TIMEOUT || (elapsed >= REPLY_SOFT_TIMEOUT && !generating)
}
fn reply_deadline_reached(
    elapsed: Duration,
    generating: bool,
    last_generating: Option<Duration>,
    candidate: bool,
) -> bool {
    if elapsed >= REPLY_ACTIVE_TIMEOUT {
        return true;
    }
    let settling = last_generating
        .is_some_and(|last| elapsed.saturating_sub(last) < REPLY_SETTLE_GRACE)
        || (candidate && elapsed < REPLY_SOFT_TIMEOUT + REPLY_SETTLE_GRACE);
    reply_timed_out(elapsed, generating || settling)
}

fn retryable_reply_read(error: &BrowserError) -> bool {
    matches!(
        error,
        BrowserError::Protocol
            | BrowserError::Timeout
            | BrowserError::Unavailable
            | BrowserError::NotRunning
    )
}

#[derive(Clone, Copy)]
struct PendingReply {
    before: usize,
    started: Instant,
}

struct ReplyPollHealth {
    started: Instant,
    last_attempt: Instant,
    last_success: Option<Instant>,
    attempts: u64,
    retries: u64,
    consecutive_failures: u8,
    generating: Option<bool>,
    last_read_ms: Option<u64>,
    max_read_ms: u64,
    used_js_heap_bytes: Option<u64>,
}

impl ReplyPollHealth {
    fn new(started: Instant) -> Self {
        Self {
            started,
            last_attempt: Instant::now(),
            last_success: None,
            attempts: 0,
            retries: 0,
            consecutive_failures: 0,
            generating: None,
            last_read_ms: None,
            max_read_ms: 0,
            used_js_heap_bytes: None,
        }
    }

    fn snapshot(&self) -> ReplyPollDiagnostics {
        ReplyPollDiagnostics {
            elapsed_seconds: self.started.elapsed().as_secs(),
            last_attempt_age_seconds: self.last_attempt.elapsed().as_secs(),
            last_success_age_seconds: self.last_success.map(|time| time.elapsed().as_secs()),
            attempts: self.attempts,
            retries: self.retries,
            consecutive_failures: self.consecutive_failures,
            generating: self.generating,
            last_read_ms: self.last_read_ms,
            max_read_ms: self.max_read_ms,
            used_js_heap_bytes: self.used_js_heap_bytes,
        }
    }
}

/// Metadata-only heartbeat for the most recent reply poll on this page.
/// Ages are relative to the diagnostic read, not provider timestamps.
#[derive(Clone, Debug, Serialize)]
pub struct ReplyPollDiagnostics {
    pub elapsed_seconds: u64,
    pub last_attempt_age_seconds: u64,
    pub last_success_age_seconds: Option<u64>,
    pub attempts: u64,
    pub retries: u64,
    pub consecutive_failures: u8,
    pub generating: Option<bool>,
    pub last_read_ms: Option<u64>,
    pub max_read_ms: u64,
    /// Approximate renderer JS heap when Chrome exposes performance.memory.
    pub used_js_heap_bytes: Option<u64>,
}

type DiagnosticReporter = Arc<dyn Fn(&str) + Send + Sync>;
type StageReporter = Arc<dyn Fn(&str, &'static str) + Send + Sync>;
type SharedStageReporter = Arc<RwLock<Option<StageReporter>>>;

#[derive(Debug, Error)]
pub enum BrowserError {
    #[error("Dedicated Chrome cannot be launched or contacted; configure a Chrome executable")]
    NotRunning,
    #[error("ChatGPT requires manual {0} in the visible dedicated Chrome window")]
    Manual(&'static str),
    #[error("ChatGPT navigation did not complete; no prompt was submitted")]
    NavigationTimeout,
    #[error("ChatGPT tab could not be made visible and focused; no prompt was submitted")]
    InteractionBlocked,
    #[error("ChatGPT send control did not become available; no prompt was submitted")]
    SendUnavailable,
    #[error("ChatGPT composer unavailable after waiting; no prompt was submitted")]
    ComposerUnavailable,
    #[error("Chrome disconnected after possible prompt submission; no automatic replay")]
    AmbiguousSubmission,
    #[error("Browser operation timed out; inspect the visible ChatGPT tab")]
    Timeout,
    #[error("The ChatGPT page changed unexpectedly; no message was sent")]
    Unavailable,
    #[error("Browser response exceeded the size limit")]
    TooLarge,
    #[error("Browser worker was cancelled")]
    Cancelled,
    #[error("ChatGPT Browser protocol error")]
    Protocol,
    #[error("ChatGPT Browser profile is invalid")]
    InvalidProfile,
    #[error("Dedicated NovaGPT Chrome profile is already in use")]
    ProfileBusy,
    #[error(
        "Browser navigation requires public HTTPS or a loopback HTTP(S) URL without credentials"
    )]
    UnsafeUrl,
    #[error("Browser control is invalid, hidden, disabled or unavailable")]
    InvalidControl,
    #[error("Development origin must be an explicit loopback HTTP origin with a port")]
    InvalidDevOrigin,
    #[error("ChatGPT left the designated subagent project; no message was sent outside it")]
    ProjectMismatch,
    #[error(
        "Could not verify or create the NovaGPT - subagents ChatGPT project; no subagent message was sent"
    )]
    ProjectSetup,
    #[error(
        "Multiple NovaGPT - subagents projects exist; configure the intended project URL. No prompt was sent"
    )]
    ProjectAmbiguous,
}

impl From<UpstreamError> for BrowserError {
    fn from(value: UpstreamError) -> Self {
        match value {
            UpstreamError::Chrome
            | UpstreamError::ChromeStartup
            | UpstreamError::UnsupportedPlatform
            | UpstreamError::VersionMismatch => Self::NotRunning,
            UpstreamError::InvalidProfile => Self::InvalidProfile,
            UpstreamError::ProfileBusy => Self::ProfileBusy,
            UpstreamError::Timeout | UpstreamError::ServiceTimeout => Self::Timeout,
            UpstreamError::Cancelled => Self::Cancelled,
            UpstreamError::TooLarge => Self::TooLarge,
            UpstreamError::SessionExpired | UpstreamError::TabClosed => Self::Unavailable,
            UpstreamError::InvalidConfig
            | UpstreamError::StoreNotOwned
            | UpstreamError::WebDriver
            | UpstreamError::Protocol
            | UpstreamError::InvalidArchive
            | UpstreamError::Integrity
            | UpstreamError::Manifest
            | UpstreamError::Download
            | UpstreamError::Unpatchable
            | UpstreamError::ForeignPatch
            | UpstreamError::Service
            | UpstreamError::Io => Self::Protocol,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct BrowserDiagnostics {
    pub browser_state: String,
    pub page_count: usize,
    pub queued_page_creations: usize,
    pub manual_check: Option<String>,
    pub page_ready: bool,
    pub automation_driver: &'static str,
    /// Bounded metadata-only lifecycle events; never includes a prompt, URL or response.
    pub recent_events: Vec<String>,
    pub last_step: Option<String>,
    /// Last reply-poll heartbeat, including read failures; not a completion signal.
    pub reply_poll: Option<ReplyPollDiagnostics>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BrowserReply {
    pub content: String,
    pub conversation_url: Option<String>,
}

struct Page {
    transport: WebDriverTab,
    background: Option<BackgroundTarget>,
    pacing: InteractionPacing,
    cancelled: AtomicBool,
    // A crashed tab must never cause automatic replay after a send event.
    submission_attempted: AtomicBool,
    // Permanent tab history: never recreate an already-used conversation if
    // its driver target becomes unavailable, even after the poller resets.
    ever_submitted: AtomicBool,
    // A challenge observed in this attempt must suppress automatic recovery.
    verification_seen: AtomicBool,
    // The first prompt was composed while the tab was still on the designated
    // project page. Later turns navigate to /c/... and skip the project check.
    project_confirmed: AtomicBool,
    send_lock: Mutex<()>,
    pending_before: Mutex<Option<PendingReply>>,
    reply_health: Mutex<Option<ReplyPollHealth>>,
    manual: Mutex<Option<String>>,
    recent_events: Mutex<VecDeque<String>>,
    previous_state: Mutex<Option<String>>,
    console: Mutex<VecDeque<BrowserConsoleEntry>>,
    console_seen: Mutex<VecDeque<String>>,
    reporter: Option<DiagnosticReporter>,
    audit: Option<(String, SharedStageReporter)>,
}
impl Page {
    async fn diagnostic(&self, stage: &'static str, flags: &str) {
        // Only fixed event names and locally generated boolean/count flags.
        // Never log the page's text, prompt, URL, cookies or CDP arguments.
        let record = if flags.is_empty() {
            stage.to_owned()
        } else {
            format!("{stage} {flags}")
        };
        {
            let mut events = self.recent_events.lock().await;
            if events.len() == MAX_DIAGNOSTIC_EVENTS {
                events.pop_front();
            }
            events.push_back(record.clone());
        }
        tracing::info!(target: "novagpt", event = %record, "subagent browser");
        if let Some(reporter) = &self.reporter {
            reporter(&record);
        }
        // Only the fixed stage name and owned opaque page ID reach the audit.
        if let Some((id, audit)) = &self.audit {
            let reporter = audit.read().ok().and_then(|slot| slot.clone());
            if let Some(reporter) = reporter {
                reporter(id, stage);
            }
        }
    }

    async fn note_state(&self, state: &Value) {
        let flags = format!(
            "phase={} page_kind={} composer={} challenge={} login={} external={} assistants={} complete={}",
            page_phase(state).as_str(),
            match state["page_kind"].as_str() {
                Some("chatgpt") => "chatgpt",
                Some("initial_blank") => "initial_blank",
                Some("navigation") => "navigation",
                Some("authentication") => "authentication",
                Some("external_other") => "external_other",
                _ => "unknown",
            },
            state["composer"] == true,
            state["challenge"] == true,
            state["login"] == true,
            state["external"] == true,
            state["assistant_count"].as_u64().unwrap_or(0).min(10_000),
            state["complete"] == true,
        );
        if state["challenge"] == true || page_phase(state) == PagePhase::Verification {
            self.verification_seen.store(true, Ordering::Release);
        }
        let mut previous = self.previous_state.lock().await;
        if previous.as_deref() != Some(flags.as_str()) {
            *previous = Some(flags.clone());
            drop(previous);
            self.diagnostic("page_state", &flags).await;
        }
    }

    async fn refresh_console(&self) {
        let Ok(entries) = self.transport.browser_log().await else {
            return;
        };
        let mut seen = self.console_seen.lock().await;
        let mut console = self.console.lock().await;
        for entry in entries.into_iter().take(MAX_DEV_EVENTS) {
            if let Some(entry) = browser_log_entry(&entry) {
                let key = format!("{}\u{0}{}", entry.kind, entry.message);
                if seen.iter().any(|known| known == &key) {
                    continue;
                }
                if seen.len() == MAX_DEV_EVENTS {
                    seen.pop_front();
                }
                seen.push_back(key);
                if console.len() == MAX_DEV_EVENTS {
                    console.pop_front();
                }
                console.push_back(entry);
            }
        }
    }

    async fn command(&self, method: &str, params: Value) -> Result<Value, BrowserError> {
        if let Some(target) = &self.background {
            target
                .command(method, params)
                .await
                .map_err(BrowserError::from)
        } else {
            // Only disposable WebDriver fixtures have no background CDP port.
            self.transport
                .cdp_execute(method, params)
                .await
                .map_err(BrowserError::from)
        }
    }

    async fn eval(&self, source: &str) -> Result<Value, BrowserError> {
        if let Some(target) = &self.background {
            target.evaluate(source).await.map_err(BrowserError::from)
        } else {
            self.transport
                .evaluate(source)
                .await
                .map_err(BrowserError::from)
        }
    }

    async fn insert_text(&self, text: &str) -> Result<(), BrowserError> {
        if let Some(target) = &self.background {
            target
                .command("Input.insertText", json!({"text":text}))
                .await
                .map(|_| ())
                .map_err(BrowserError::from)
        } else {
            self.transport
                .insert_text(text)
                .await
                .map_err(BrowserError::from)
        }
    }

    async fn click_at(&self, x: f64, y: f64) -> Result<(), BrowserError> {
        if !x.is_finite()
            || !y.is_finite()
            || !(0.0..=100_000.0).contains(&x)
            || !(0.0..=100_000.0).contains(&y)
        {
            return Err(BrowserError::Protocol);
        }
        // A person moves the pointer before pressing a button. Emit a short,
        // jittered path so the press is not the first mouse event the page
        // ever sees at that point.
        let steps = self.pacing.pointer_steps;
        if steps > 0 {
            let start_x = (x - 120.0).max(1.0);
            let start_y = (y + 60.0).max(1.0);
            for step in 1..=steps {
                let progress = f64::from(step) / f64::from(steps);
                let point_x = start_x + (x - start_x) * progress + interaction::wobble(1.5);
                let point_y = start_y + (y - start_y) * progress + interaction::wobble(1.5);
                self.command(
                    "Input.dispatchMouseEvent",
                    json!({"type":"mouseMoved","x":point_x,"y":point_y,"buttons":0}),
                )
                .await?;
                sleep(interaction::jittered(
                    self.pacing.pointer_delay,
                    self.pacing.pointer_jitter,
                ))
                .await;
            }
        }
        if let Some(target) = &self.background {
            target
                .commands(&[
                    (
                        "Input.dispatchMouseEvent",
                        json!({"type":"mousePressed","x":x,"y":y,"button":"left","clickCount":1}),
                    ),
                    (
                        "Input.dispatchMouseEvent",
                        json!({"type":"mouseReleased","x":x,"y":y,"button":"left","clickCount":1}),
                    ),
                ])
                .await
                .map(|_| ())
                .map_err(BrowserError::from)
        } else {
            self.transport
                .click_at(x, y)
                .await
                .map_err(BrowserError::from)
        }
    }

    /// Run a small ordered batch of input commands. The background transport
    /// keeps them on one socket; the WebDriver fixture sends them in order.
    async fn input_batch(&self, requests: &[(&str, Value)]) -> Result<(), BrowserError> {
        if let Some(target) = &self.background {
            target
                .commands(requests)
                .await
                .map(|_| ())
                .map_err(BrowserError::from)
        } else {
            for (method, params) in requests {
                self.transport
                    .cdp_execute(method, params.clone())
                    .await
                    .map_err(BrowserError::from)?;
            }
            Ok(())
        }
    }

    /// Insert the prompt the way a person would. Short ASCII prompts are sent
    /// as individual key presses (with Shift+Enter for newlines); longer or
    /// non-ASCII prompts use one trusted text insertion because Chrome does
    /// not expose a user-permitted clipboard paste to an automation client.
    /// Returns `true` when keystrokes were used.
    async fn type_prompt(&self, text: &str) -> Result<bool, BrowserError> {
        let normalized = text.replace("\r\n", "\n");
        let characters = normalized.chars().count();
        if !normalized.is_ascii() || characters > self.pacing.max_typed_chars {
            self.insert_text(&normalized).await?;
            return Ok(false);
        }
        let mut batch: Vec<(&str, Value)> = Vec::with_capacity(4);
        for character in normalized.chars() {
            if character == '\n' {
                if !batch.is_empty() {
                    self.input_batch(&batch).await?;
                    batch.clear();
                }
                // Enter alone sends a message in ChatGPT; Shift+Enter inserts
                // the newline a person would type.
                self.input_batch(&[
                    (
                        "Input.dispatchKeyEvent",
                        json!({"type":"keyDown","key":"Enter","code":"Enter","windowsVirtualKeyCode":13,"modifiers":8,"text":"\r","unmodifiedText":"\r"}),
                    ),
                    (
                        "Input.dispatchKeyEvent",
                        json!({"type":"keyUp","key":"Enter","code":"Enter","windowsVirtualKeyCode":13,"modifiers":8}),
                    ),
                ])
                .await?;
            } else {
                let key = character.to_string();
                batch.push((
                    "Input.dispatchKeyEvent",
                    json!({"type":"keyDown","key":key,"text":key,"unmodifiedText":key}),
                ));
                batch.push(("Input.dispatchKeyEvent", json!({"type":"keyUp","key":key})));
                if batch.len() == 4 {
                    self.input_batch(&batch).await?;
                    batch.clear();
                }
            }
            sleep(interaction::jittered(
                self.pacing.key_delay,
                self.pacing.key_jitter,
            ))
            .await;
        }
        if !batch.is_empty() {
            self.input_batch(&batch).await?;
        }
        Ok(true)
    }

    async fn manual_focus(&self, stage: &'static str) -> BrowserError {
        *self.manual.lock().await = Some("focus".to_owned());
        self.diagnostic(stage, "").await;
        BrowserError::Manual("focus")
    }

    /// Check without requesting activation; a lost focus must not submit.
    async fn require_send_focus(&self) -> Result<(), BrowserError> {
        let focus = self
            .eval("({visible:document.visibilityState === 'visible', focused:document.hasFocus()})")
            .await?;
        if focus["visible"] != true || focus["focused"] != true {
            return Err(self
                .manual_focus("manual_focus_required_before_submit")
                .await);
        }
        Ok(())
    }

    /// After composition, allow transient focus loss to recover without
    /// raising Chrome again. The draft and live page are rechecked afterwards.
    async fn recover_composition_focus(&self) -> Result<(), BrowserError> {
        let focus = self
            .eval("({visible:document.visibilityState === 'visible', focused:document.hasFocus()})")
            .await?;
        if focus["visible"] == true && focus["focused"] == true {
            return Ok(());
        }
        self.diagnostic(
            "composition_focus_lost",
            &format!(
                "visible={} focused={}",
                focus["visible"] == true,
                focus["focused"] == true
            ),
        )
        .await;
        match self.wait_for_focus().await {
            Ok(()) => {
                self.diagnostic("composition_focus_restored", "").await;
                Ok(())
            }
            Err(BrowserError::InteractionBlocked) => Err(self
                .manual_focus("manual_focus_required_before_submit")
                .await),
            Err(error) => Err(error),
        }
    }

    /// Raise this tab and require the page to report itself visible and
    /// focused before input. A hidden or unfocused document cannot receive
    /// human input, so dispatching keystrokes there is both ineffective and
    /// an automation tell.
    async fn ensure_interactive(&self) -> Result<(), BrowserError> {
        if let Some(target) = &self.background {
            target.bring_to_front().await.map_err(BrowserError::from)?;
        } else {
            self.transport
                .cdp_execute("Page.bringToFront", json!({}))
                .await
                .map_err(BrowserError::from)?;
        }
        self.wait_for_focus().await
    }

    async fn wait_for_focus(&self) -> Result<(), BrowserError> {
        let deadline = Instant::now() + self.pacing.reveal_timeout;
        let mut focused_once = false;
        loop {
            let state = self
                .eval("({visible:document.visibilityState === 'visible', focused:document.hasFocus()})")
                .await?;
            let focused = state["visible"] == true && state["focused"] == true;
            if focused && focused_once {
                return Ok(());
            }
            focused_once = focused;
            if Instant::now() >= deadline {
                self.diagnostic(
                    "focus_timeout",
                    &format!(
                        "visible={} focused={}",
                        state["visible"] == true,
                        state["focused"] == true
                    ),
                )
                .await;
                return Err(BrowserError::InteractionBlocked);
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
}
struct Inner {
    config: ManagedConfig,
    runtime: Mutex<Option<UndetectedChrome>>,
    stopping: AtomicBool,
    dev_origin: Option<reqwest::Url>,
    create_lock: Mutex<()>,
    /// Only one worker may own the foreground while composing and submitting.
    /// New tabs also take this lock because Chrome activates them.
    /// Background reply polling never holds it.
    foreground_lock: Mutex<()>,
    pages: Mutex<HashMap<String, Arc<Page>>>,
    reporter: Option<DiagnosticReporter>,
    audit: SharedStageReporter,
    pacing: InteractionPacing,
    last_open: Mutex<Option<Instant>>,
    /// Optional validated ChatGPT project used as the start page for every
    /// worker tab, so subagent conversations can be removed together.
    project_url: RwLock<Option<String>>,
    project_setup_lock: Mutex<()>,
    auto_project: AtomicBool,
}
#[derive(Clone)]
pub struct ChatGptBrowser {
    inner: Arc<Inner>,
}

/// Non-transferable local handle to the exact page allocation opened by this
/// browser instance. It cannot authorize a remote MCP request by itself.
#[derive(Clone)]
pub struct OwnedChatTab {
    owner: std::sync::Weak<Inner>,
    page: std::sync::Weak<Page>,
    id: String,
    project: Option<String>,
}

/// Bounded observation from the original target, without foreground activation.
pub struct OwnedChatObservation {
    pub url: String,
    pub marker_present: bool,
}

impl OwnedChatTab {
    /// Observe only the URL and whether the last user turn contains a locally
    /// supplied 256-bit hex marker. Never return the turn text or log the marker.
    pub async fn observe(&self, marker: &str) -> Result<OwnedChatObservation, BrowserError> {
        if marker.len() != 64 || !marker.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BrowserError::Protocol);
        }
        let owner = self.owner.upgrade().ok_or(BrowserError::Unavailable)?;
        let page = self.page.upgrade().ok_or(BrowserError::Unavailable)?;
        let current = || async {
            owner
                .pages
                .lock()
                .await
                .get(&self.id)
                .is_some_and(|p| Arc::ptr_eq(p, &page))
                && !page.transport.is_closed()
                && !page.cancelled.load(Ordering::Acquire)
        };
        if !current().await || page.background.is_none() {
            return Err(BrowserError::Unavailable);
        }
        let marker = serde_json::to_string(marker).map_err(|_| BrowserError::Protocol)?;
        let value = page.eval(&format!(r#"(() => {{
            const users = document.querySelectorAll('[data-message-author-role="user"]');
            const last = users[users.length - 1];
            return {{url:location.href, marker_present:!!last && (last.textContent || '').includes({marker})}};
        }})()"#)).await?;
        let raw = value["url"].as_str().ok_or(BrowserError::Protocol)?;
        let url = project::owned_conversation_url(raw, self.project.as_deref())
            .or_else(|| {
                project::project_url(raw)
                    .filter(|url| Some(url.as_str()) == self.project.as_deref())
            })
            .ok_or(BrowserError::Protocol)?;
        let marker_present = value["marker_present"]
            .as_bool()
            .ok_or(BrowserError::Protocol)?
            && page.ever_submitted.load(Ordering::Acquire);
        if !current().await {
            return Err(BrowserError::Unavailable);
        }
        Ok(OwnedChatObservation {
            url,
            marker_present,
        })
    }
}

impl ChatGptBrowser {
    /// Capture the current owned target; later recovery/replacement does not
    /// transfer this handle to the new page. No browser secrets are exposed.
    pub async fn owned_chat_tab(&self, id: &str) -> Result<OwnedChatTab, BrowserError> {
        let page = self.page(id).await?;
        if page.background.is_none() {
            return Err(BrowserError::Unavailable);
        }
        Ok(OwnedChatTab {
            owner: Arc::downgrade(&self.inner),
            page: Arc::downgrade(&page),
            id: id.to_owned(),
            project: self.project_url(),
        })
    }
    pub fn new(
        executable: impl AsRef<Path>,
        profile: impl AsRef<Path>,
    ) -> Result<Self, BrowserError> {
        let root = ChromeDriverStore::default_root().map_err(|_| BrowserError::NotRunning)?;
        let store = ChromeDriverStore::new(root).map_err(BrowserError::from)?;
        Self::with_driver(executable, profile, DriverChoice::Install(Arc::new(store)))
    }

    /// Construct with an explicit managed-driver source. The Chrome process is
    /// launched lazily on the first tab operation, matching the previous
    /// lifecycle and avoiding work when subagents are never used.
    pub fn with_driver(
        executable: impl AsRef<Path>,
        profile: impl AsRef<Path>,
        driver: DriverChoice,
    ) -> Result<Self, BrowserError> {
        let executable = executable.as_ref();
        let profile = profile.as_ref();
        if !executable.is_file() || !profile.is_absolute() {
            return Err(BrowserError::InvalidProfile);
        }
        if profile.exists() && profile.is_symlink() {
            return Err(BrowserError::InvalidProfile);
        }
        let config = ManagedConfig::new(executable, profile, driver);
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                runtime: Mutex::new(None),
                stopping: AtomicBool::new(false),
                dev_origin: None,
                create_lock: Mutex::new(()),
                foreground_lock: Mutex::new(()),
                pages: Mutex::new(HashMap::new()),
                reporter: None,
                audit: Arc::new(RwLock::new(None)),
                pacing: InteractionPacing::human(),
                last_open: Mutex::new(None),
                project_url: RwLock::new(None),
                project_setup_lock: Mutex::new(()),
                auto_project: AtomicBool::new(true),
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_test_session(
        session: novagpt_browser_driver::undetected::WebDriverSession,
    ) -> Self {
        use std::path::PathBuf;
        let placeholder = PathBuf::from("/nonexistent/novagpt-test");
        let config = ManagedConfig::new(
            &placeholder,
            "/nonexistent/novagpt-test-profile",
            DriverChoice::Existing(placeholder.clone()),
        );
        Self {
            inner: Arc::new(Inner {
                config,
                runtime: Mutex::new(Some(UndetectedChrome::from_session_for_test(session))),
                stopping: AtomicBool::new(false),
                dev_origin: None,
                create_lock: Mutex::new(()),
                foreground_lock: Mutex::new(()),
                pages: Mutex::new(HashMap::new()),
                reporter: None,
                audit: Arc::new(RwLock::new(None)),
                pacing: InteractionPacing::instant(),
                last_open: Mutex::new(None),
                project_url: RwLock::new(None),
                project_setup_lock: Mutex::new(()),
                auto_project: AtomicBool::new(false),
            }),
        }
    }

    /// Identity of a local browser owner, never a remote conversation or tab.
    pub fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    async fn chrome(&self) -> Result<UndetectedChrome, BrowserError> {
        let mut runtime = self.inner.runtime.lock().await;
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(BrowserError::Cancelled);
        }
        if let Some(chrome) = runtime.as_ref() {
            return Ok(chrome.clone());
        }
        let chrome = UndetectedChrome::launch(self.inner.config.clone())
            .await
            .map_err(BrowserError::from)?;
        *runtime = Some(chrome.clone());
        Ok(chrome)
    }

    /// Explicitly close the WebDriver session, ChromeDriver child, and owned
    /// Chrome. Idempotent; normally the process is terminated when the last
    /// handle is dropped.
    pub async fn shutdown(&self) {
        self.inner.stopping.store(true, Ordering::Release);
        // Signal pollers and foreground input before waiting for admission
        // locks. Cancellation of this shutdown cannot resurrect admission.
        for page in self.inner.pages.lock().await.values() {
            page.cancelled.store(true, Ordering::Release);
        }
        let _creation = self.inner.create_lock.lock().await;
        let _foreground = self.inner.foreground_lock.lock().await;
        let mut runtime = self.inner.runtime.lock().await;
        self.inner.pages.lock().await.clear();
        if let Some(chrome) = runtime.as_ref() {
            chrome.shutdown().await;
        }
        runtime.take();
    }

    /// Optionally restrict local browsing to one exact HTTP development origin.
    /// Without this setting, standard loopback hosts are available by default.
    pub fn with_dev_origin(mut self, origin: &str) -> Result<Self, BrowserError> {
        let approved = local_dev_origin(origin)?;
        let inner = Arc::get_mut(&mut self.inner).ok_or(BrowserError::Protocol)?;
        inner.dev_origin = Some(approved);
        Ok(self)
    }

    /// Replace the human interaction pacing. Production uses
    /// [`InteractionPacing::human`]; deterministic tests and embedders that
    /// drive their own page can use [`InteractionPacing::instant`].
    pub fn with_pacing(mut self, pacing: InteractionPacing) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.pacing = pacing;
        }
        self
    }

    fn approved_url(&self, input: &str) -> Result<reqwest::Url, BrowserError> {
        if let Ok(url) = public_https_url(input) {
            return Ok(url);
        }
        let url = loopback_url(input)?;
        if let Some(origin) = &self.inner.dev_origin
            && url.origin() != origin.origin()
        {
            return Err(BrowserError::UnsafeUrl);
        }
        Ok(url)
    }

    /// Forward redacted browser lifecycle steps to an embedding UI (e.g. the
    /// TUI Activity tab). Install before cloning the browser handle.
    pub fn with_diagnostic_reporter(
        mut self,
        reporter: impl Fn(&str) + Send + Sync + 'static,
    ) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.reporter = Some(Arc::new(reporter));
        }
        self
    }

    /// Install a metadata-only observer even when the owner is already shared.
    /// No flags, page content or provider URL are passed to this callback.
    pub fn set_stage_reporter(
        &self,
        reporter: impl Fn(&str, &'static str) + Send + Sync + 'static,
    ) -> Result<(), BrowserError> {
        let mut slot = self
            .inner
            .audit
            .write()
            .map_err(|_| BrowserError::Unavailable)?;
        *slot = Some(Arc::new(reporter));
        Ok(())
    }

    /// Starts ordinary Chrome *without* any remote debugging or automation
    /// switches. The user performs all authentication steps visibly, closes
    /// this window, then starts NovaGPT's automation-capable server separately.
    pub async fn manual_login(
        executable: impl AsRef<Path>,
        profile: impl AsRef<Path>,
    ) -> Result<(), BrowserError> {
        novagpt_browser_driver::undetected::manual_login(
            executable.as_ref(),
            profile.as_ref(),
            HOME,
        )
        .await
        .map_err(BrowserError::from)
    }

    async fn create_tab(
        &self,
        chrome: &UndetectedChrome,
        url: &str,
    ) -> Result<WebDriverTab, BrowserError> {
        let epoch = chrome.epoch();
        match chrome.new_tab(url).await {
            Ok(tab) => Ok(tab),
            Err(
                UpstreamError::SessionExpired
                | UpstreamError::TabClosed
                | UpstreamError::WebDriver
                | UpstreamError::Chrome
                | UpstreamError::ChromeStartup,
            ) => {
                chrome
                    .reconnect_if_epoch(epoch)
                    .await
                    .map_err(BrowserError::from)?;
                chrome.new_tab(url).await.map_err(BrowserError::from)
            }
            Err(error) => Err(BrowserError::from(error)),
        }
    }

    /// Explicit ChatGPT project override. When unset, production automatically
    /// prepares the NovaGPT - subagents project on first worker start.
    pub fn set_project_url(&self, project: Option<&str>) -> Result<(), BrowserError> {
        let normalized = match project {
            Some(raw) => Some(project::project_url(raw).ok_or(BrowserError::Protocol)?),
            None => None,
        };
        let mut current = self
            .inner
            .project_url
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *current = normalized;
        Ok(())
    }

    fn project_url(&self) -> Option<String> {
        self.inner
            .project_url
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub async fn open(&self, id: &str) -> Result<(), BrowserError> {
        if !safe_id(id) {
            return Err(BrowserError::Protocol);
        }
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(BrowserError::Cancelled);
        }
        if let Some(project) = self.project_url() {
            return self.open_url(id, &project, false).await;
        }
        if !self.inner.auto_project.load(Ordering::Relaxed) {
            return self.open_url(id, HOME, false).await;
        }
        // Only one worker discovers or creates the project. The first worker's
        // own tab performs setup and then sends its task; no setup tab is made.
        let _setup_guard = self.inner.project_setup_lock.lock().await;
        if let Some(project) = self.project_url() {
            return self.open_url(id, &project, false).await;
        }
        // A manual verification resume reuses the same unsent worker tab.
        // New workers start at the cached URL when available, otherwise home.
        let page = if let Ok(page) = self.page(id).await {
            page
        } else {
            let start = project_setup::cached(&self.inner.config.profile)
                .await
                .unwrap_or_else(|| HOME.to_owned());
            self.open_url(id, &start, false).await?;
            self.page(id).await?
        };
        let setup_result = {
            let _foreground_guard = self.inner.foreground_lock.lock().await;
            project_setup::ensure(&page.transport, &self.inner.config.profile).await
        };
        match setup_result {
            Ok(project) => {
                self.set_project_url(Some(&project))?;
                Ok(())
            }
            Err(error @ BrowserError::Manual(_)) => {
                // Keep this visible tab for human verification and resume.
                Err(error)
            }
            Err(error) => {
                // Failed discovery must not leave an orphaned worker tab.
                let _ = self.close(id).await;
                Err(error)
            }
        }
    }

    /// Reopen an existing ChatGPT conversation in a new owned tab. Only a
    /// validated `https://chatgpt.com/c/<id>` URL is accepted. The reopened
    /// tab skips the project guard: the conversation already exists in the
    /// user's account and no new chat is created outside the project.
    pub async fn open_at(&self, id: &str, conversation: &str) -> Result<(), BrowserError> {
        let conversation = project::conversation_url(conversation).ok_or(BrowserError::Protocol)?;
        self.open_url(id, &conversation, true).await
    }

    async fn open_url(&self, id: &str, url: &str, conversation: bool) -> Result<(), BrowserError> {
        if !safe_id(id) {
            return Err(BrowserError::Protocol);
        }
        let _serial = self.inner.create_lock.lock().await;
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(BrowserError::Cancelled);
        }
        // Tabs are created one at a time. A short randomized gap keeps six
        // concurrent workers from starting six top-level navigations in the
        // same instant, without requiring every caller to pace itself.
        let gap =
            interaction::jittered(self.inner.pacing.tab_gap, self.inner.pacing.tab_gap_jitter);
        let previous = *self.inner.last_open.lock().await;
        if let Some(previous) = previous {
            let elapsed = previous.elapsed();
            if elapsed < gap {
                sleep(gap - elapsed).await;
            }
        }
        // Opening a tab can activate it even while another worker is typing.
        // Never steal the foreground between its focus check and submission.
        let _foreground_guard = self.inner.foreground_lock.lock().await;
        let chrome = self.chrome().await?;
        {
            let mut pages = self.inner.pages.lock().await;
            // Preserve other agents' stale handles until their send state can
            // determine whether a pre-submission recovery is safe.
            if pages
                .get(id)
                .is_some_and(|page| !page.transport.is_closed())
            {
                return Err(BrowserError::Unavailable);
            }
            pages.remove(id);
        }
        let transport = self
            .create_tab(&chrome, if id == BROWSE_TAB { "" } else { url })
            .await?;
        let background = if chrome.debug_port() == 0 {
            // WebDriver-only test fixture.
            None
        } else {
            Some(
                BackgroundTarget::new(chrome.debug_port(), transport.handle())
                    .map_err(BrowserError::from)?,
            )
        };
        let page = Arc::new(Page {
            transport,
            background,
            pacing: self.inner.pacing,
            cancelled: AtomicBool::new(false),
            submission_attempted: AtomicBool::new(false),
            ever_submitted: AtomicBool::new(false),
            verification_seen: AtomicBool::new(false),
            project_confirmed: AtomicBool::new(conversation),
            send_lock: Mutex::new(()),
            pending_before: Mutex::new(None),
            reply_health: Mutex::new(None),
            manual: Mutex::new(None),
            recent_events: Mutex::new(VecDeque::new()),
            previous_state: Mutex::new(None),
            console: Mutex::new(VecDeque::new()),
            console_seen: Mutex::new(VecDeque::new()),
            reporter: self.inner.reporter.clone(),
            audit: Some((id.to_owned(), self.inner.audit.clone())),
        });
        page.diagnostic("tab_opened", "").await;
        if self.inner.stopping.load(Ordering::Acquire) {
            let _ = page.transport.close().await;
            return Err(BrowserError::Cancelled);
        }
        self.inner.pages.lock().await.insert(id.to_owned(), page);
        *self.inner.last_open.lock().await = Some(Instant::now());
        Ok(())
    }

    async fn page(&self, id: &str) -> Result<Arc<Page>, BrowserError> {
        let page = self
            .inner
            .pages
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or(BrowserError::Unavailable)?;
        if page.transport.is_closed() {
            return Err(BrowserError::Unavailable);
        }
        Ok(page)
    }

    pub async fn diagnostics(&self, id: Option<&str>) -> BrowserDiagnostics {
        let (target, page_count) = {
            let pages = self.inner.pages.lock().await;
            (id.and_then(|id| pages.get(id).cloned()), pages.len())
        };
        let (manual, recent_events, reply_poll) = if let Some(page) = &target {
            (
                page.manual.lock().await.clone(),
                page.recent_events
                    .lock()
                    .await
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>(),
                page.reply_health
                    .lock()
                    .await
                    .as_ref()
                    .map(ReplyPollHealth::snapshot),
            )
        } else {
            (None, Vec::new(), None)
        };
        let page_ready = target.is_some();
        let browser_state = {
            let runtime = self.inner.runtime.lock().await;
            match runtime.as_ref() {
                Some(chrome) => chrome.status().await.to_string(),
                None => "stopped".to_owned(),
            }
        };
        let last_step = recent_events.last().cloned();
        BrowserDiagnostics {
            browser_state,
            page_count,
            queued_page_creations: 0,
            manual_check: manual,
            page_ready,
            automation_driver: "chrome-driver-webdriver",
            recent_events,
            last_step,
            reply_poll,
        }
    }

    pub async fn send(&self, id: &str, prompt: &str) -> Result<BrowserReply, BrowserError> {
        self.send_observed(id, prompt, None).await
    }

    /// Release startup admission once the submitted turn is observed or the
    /// bounded acknowledgement window expires, without waiting for the reply.
    pub async fn send_with_submission(
        &self,
        id: &str,
        prompt: &str,
        submitted: oneshot::Sender<()>,
    ) -> Result<BrowserReply, BrowserError> {
        self.send_observed(id, prompt, Some(submitted)).await
    }

    async fn send_observed(
        &self,
        id: &str,
        prompt: &str,
        mut submitted: Option<oneshot::Sender<()>>,
    ) -> Result<BrowserReply, BrowserError> {
        if prompt.trim().is_empty() || prompt.len() > MAX_PROMPT {
            return Err(BrowserError::TooLarge);
        }
        // Recreating a tab that was last seen showing a challenge would
        // silently reconnect through the interstitial. Ask for the visible
        // human step instead; a ready composer clears the marker below.
        let challenged = self
            .inner
            .pages
            .lock()
            .await
            .get(id)
            .cloned()
            .filter(|page| {
                page.verification_seen.load(Ordering::Acquire) && page.transport.is_closed()
            });
        if let Some(page) = challenged {
            *page.manual.lock().await = Some("verification".to_owned());
            page.diagnostic("recovery_blocked_by_verification", "")
                .await;
            return Err(BrowserError::Manual("verification"));
        }
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(BrowserError::Cancelled);
        }
        let original = self.inner.pages.lock().await.get(id).cloned();
        let epoch = self
            .inner
            .runtime
            .lock()
            .await
            .as_ref()
            .map(UndetectedChrome::epoch);
        let submitted_in_this_call = AtomicBool::new(false);
        let mut outcome = self
            .send_inner(id, prompt, &mut submitted, &submitted_in_this_call)
            .await;
        if matches!(
            outcome,
            Err(BrowserError::Unavailable
                | BrowserError::Protocol
                | BrowserError::Timeout
                | BrowserError::NotRunning)
        ) {
            let current = self.inner.pages.lock().await.get(id).cloned();
            // The original allocation remains authoritative even if it was
            // closed/replaced while a command was in flight.
            let attempted = submitted_in_this_call.load(Ordering::Acquire)
                || original
                    .as_ref()
                    .into_iter()
                    .chain(current.as_ref())
                    .any(|page| page.submission_attempted.load(Ordering::Acquire));
            if current.is_none() || self.inner.stopping.load(Ordering::Acquire) {
                return if attempted {
                    Err(BrowserError::AmbiguousSubmission)
                } else {
                    Err(BrowserError::Cancelled)
                };
            }
            if attempted {
                // Try one bounded, strictly read-only observation recovery
                // on the exact original allocation. Never recreate the tab
                // or call send_inner with a prompt after possible dispatch.
                if let (Some(original), Some(current)) = (&original, &current)
                    && Arc::ptr_eq(original, current)
                    && let Some(recovered) = self.try_observe_pending(current, &mut submitted).await
                {
                    outcome = recovered;
                    if outcome.is_ok()
                        || matches!(
                            outcome,
                            Err(BrowserError::Manual(_) | BrowserError::Cancelled)
                        )
                    {
                        return outcome;
                    }
                }
                // A response timeout is not evidence of a Chrome disconnect.
                // Both remain uncertain and neither permits prompt replay.
                return if matches!(outcome, Err(BrowserError::Timeout)) {
                    Err(BrowserError::Timeout)
                } else {
                    Err(BrowserError::AmbiguousSubmission)
                };
            }
            // No possible submission occurred. Recover the driver/session and
            // retry the unsent prompt exactly once; this is the only automatic
            // replay path, and it is gated on submission_attempted == false.
            if let Some(epoch) = epoch
                && self.reconnect_runtime(epoch).await.is_ok()
            {
                outcome = self
                    .send_inner(id, prompt, &mut submitted, &submitted_in_this_call)
                    .await;
                let attempted = submitted_in_this_call.load(Ordering::Acquire)
                    || self
                        .inner
                        .pages
                        .lock()
                        .await
                        .get(id)
                        .is_some_and(|page| page.submission_attempted.load(Ordering::Acquire));
                if attempted && outcome.as_ref().is_err_and(retryable_reply_read) {
                    return if matches!(outcome, Err(BrowserError::Timeout)) {
                        Err(BrowserError::Timeout)
                    } else {
                        Err(BrowserError::AmbiguousSubmission)
                    };
                }
            }
        }
        outcome
    }

    async fn try_observe_pending(
        &self,
        page: &Page,
        submitted: &mut Option<oneshot::Sender<()>>,
    ) -> Option<Result<BrowserReply, BrowserError>> {
        if page.transport.is_closed() || page.cancelled.load(Ordering::Acquire) {
            return None;
        }
        let _guard = page.send_lock.lock().await;
        let pending = (*page.pending_before.lock().await)?;
        if pending.started.elapsed() >= REPLY_ACTIVE_TIMEOUT {
            return None;
        }
        if let Some(signal) = submitted.take() {
            let _ = signal.send(());
        }
        sleep(Duration::from_secs(2)).await;
        if page.cancelled.load(Ordering::Acquire) || page.transport.is_closed() {
            return None;
        }
        page.diagnostic("reply_observation_restarted", "").await;
        Some(
            self.poll_reply(page, pending, 0, false, false, submitted)
                .await,
        )
    }

    async fn reconnect_runtime(&self, epoch: u64) -> Result<(), BrowserError> {
        // Match open/shutdown ordering. Never invalidate another worker's
        // session while it holds the foreground input boundary.
        let _creation = self.inner.create_lock.lock().await;
        let _foreground = self.inner.foreground_lock.lock().await;
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(BrowserError::Cancelled);
        }
        let runtime = self.inner.runtime.lock().await;
        let chrome = runtime.as_ref().ok_or(BrowserError::NotRunning)?;
        // A page-level error is not sufficient evidence of a dead session.
        if chrome.epoch() == epoch
            && let Ok(session) = chrome.session().await
            && !session.is_closed()
            && session.handles().await.is_ok()
        {
            return Ok(());
        }
        chrome
            .reconnect_if_epoch(epoch)
            .await
            .map(|_| ())
            .map_err(BrowserError::from)
    }

    async fn send_inner(
        &self,
        id: &str,
        prompt: &str,
        submitted: &mut Option<oneshot::Sender<()>>,
        submitted_in_this_call: &AtomicBool,
    ) -> Result<BrowserReply, BrowserError> {
        let page = match self.page(id).await {
            Ok(page) => page,
            Err(error) => {
                let stale = self.inner.pages.lock().await.get(id).cloned();
                if let Some(stale) = stale {
                    if stale.submission_attempted.load(Ordering::Acquire)
                        || stale.ever_submitted.load(Ordering::Acquire)
                    {
                        stale.diagnostic("recovery_blocked_after_send", "").await;
                        return Err(BrowserError::AmbiguousSubmission);
                    }
                    // Only recover a page that never attempted submission.
                    // Keep the same owned profile; never replay a sent prompt.
                    self.open(id).await?;
                    let recovered = self.page(id).await?;
                    recovered.diagnostic("tab_recovered_before_send", "").await;
                    recovered
                } else {
                    return Err(error);
                }
            }
        };
        // The previous send poller must leave before a new prompt resets its
        // cancellation flag or reuses the per-tab pending response state.
        let _send_guard = page.send_lock.lock().await;
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(BrowserError::Cancelled);
        }
        page.cancelled.store(false, Ordering::Relaxed);
        page.diagnostic("send_started", "").await;
        // Resuming a pending turn is strictly observation-only, including
        // when the composer is absent while a tool call is in progress.
        let existing = *page.pending_before.lock().await;
        if let Some(pending) = existing {
            if let Some(signal) = submitted.take() {
                let _ = signal.send(());
            }
            return self
                .poll_reply(&page, pending, 0, false, false, submitted)
                .await;
        }
        if page.submission_attempted.load(Ordering::Acquire) {
            return Err(BrowserError::AmbiguousSubmission);
        }
        // A new Chrome target may still be navigating when the first worker
        // request arrives. Give the real page time to render instead of
        // immediately reporting a false authentication challenge.
        let ready_deadline = Instant::now() + Duration::from_secs(20);
        let mut navigation_retry_logged = false;
        let state = loop {
            if page.cancelled.load(Ordering::Relaxed) {
                return Err(BrowserError::Cancelled);
            }
            let state = match self.dom_state(&page).await {
                Ok(state) => state,
                // Navigation may switch execution contexts while the newly created
                // tab navigates. Keep the same bounded wait as the original adapter.
                Err(BrowserError::Protocol) if Instant::now() < ready_deadline => {
                    if !navigation_retry_logged {
                        page.diagnostic("navigation_context_retry", "").await;
                        navigation_retry_logged = true;
                    }
                    sleep(Duration::from_millis(250)).await;
                    continue;
                }
                Err(error) => {
                    page.diagnostic("page_probe_failed", "").await;
                    return Err(error);
                }
            };
            page.note_state(&state).await;
            match page_phase(&state) {
                PagePhase::Ready | PagePhase::Authentication | PagePhase::Verification => {
                    break state;
                }
                PagePhase::Navigation | PagePhase::Unavailable => {
                    if Instant::now() >= ready_deadline {
                        if page_phase(&state) == PagePhase::Navigation {
                            page.diagnostic("navigation_timeout", "").await;
                            return Err(BrowserError::NavigationTimeout);
                        }
                        page.diagnostic("composer_unavailable", "").await;
                        return Err(BrowserError::ComposerUnavailable);
                    }
                }
            }
            sleep(Duration::from_millis(250)).await;
        };
        if let Some(manual) = manual_reason(&state) {
            *page.manual.lock().await = Some(manual.to_string());
            page.diagnostic("manual_check_required", manual).await;
            return Err(BrowserError::Manual(manual));
        }
        *page.manual.lock().await = None;
        // A ready composer proves the earlier challenge is gone; later
        // failures may use the normal bounded recovery path again.
        page.verification_seen.store(false, Ordering::Release);
        // With a designated project, the first prompt must still be composed
        // on the project page. ChatGPT can navigate away on its own; sending
        // then would silently create a chat outside the project that the user
        // cannot delete as one group. The check is skipped for a reopened
        // conversation and for later turns in the same tab.
        if !page.project_confirmed.load(Ordering::Acquire)
            && let Some(project) = self.project_url()
        {
            let current = state["url"].as_str().unwrap_or_default();
            if current != project {
                page.diagnostic("project_mismatch", "").await;
                return Err(BrowserError::ProjectMismatch);
            }
        }
        page.diagnostic("composer_ready", "").await;
        let pending = *page.pending_before.lock().await;
        if pending.is_none() && page.submission_attempted.load(Ordering::Acquire) {
            return Err(BrowserError::AmbiguousSubmission);
        }
        let before_users = state["user_count"].as_u64().unwrap_or(0);
        let before_generating = state["generating"] == true;
        let awaiting_ack = pending.is_none();
        if !awaiting_ack && let Some(signal) = submitted.take() {
            let _ = signal.send(());
        }
        let pending = if let Some(pending) = pending {
            pending
        } else {
            let before = state["assistant_count"].as_u64().unwrap_or(0) as usize;
            // A human does not start typing the instant a composer renders.
            sleep(interaction::jittered(
                page.pacing.settle_after_ready,
                page.pacing.settle_jitter,
            ))
            .await;
            // Per-page send locks cannot protect Chrome's shared foreground.
            // Release this immediately after submitting, not after the reply.
            let _foreground_guard = self.inner.foreground_lock.lock().await;
            // Input into a hidden or unfocused tab is not something a person
            // can do. Raise this tab and refuse to type unless the document
            // confirms it is visible and focused.
            if self.inner.stopping.load(Ordering::Acquire)
                || page.cancelled.load(Ordering::Acquire)
                || page.transport.is_closed()
            {
                return Err(BrowserError::Cancelled);
            }
            match page.ensure_interactive().await {
                Err(BrowserError::InteractionBlocked) => {
                    return Err(page.manual_focus("manual_focus_required").await);
                }
                other => other?,
            }
            page.diagnostic("tab_interactive", "").await;
            // Select the actual visible, editable textbox (not its wrapper).
            // Replacing a selection via browser input generates real input events,
            // unlike writing directly to the DOM or dispatching fake events.
            let focused = page
                .eval(&ui_expression(
                    r#"const el = findEditor();
                    if (!el) return false;
                    el.focus();
                    if (el.tagName === 'TEXTAREA') {
                        el.select();
                    } else {
                        const selection = window.getSelection();
                        const range = document.createRange();
                        range.selectNodeContents(el);
                        selection.removeAllRanges();
                        selection.addRange(range);
                    }
                    return document.activeElement === el;"#,
                ))
                .await?;
            if focused != Value::Bool(true) {
                return Err(page.manual_focus("composer_focus_failed").await);
            }
            page.diagnostic("composer_focused", "").await;
            let typed = page.type_prompt(prompt).await?;
            page.recover_composition_focus().await?;
            page.diagnostic(
                if typed {
                    "text_input_typed"
                } else {
                    "text_input_inserted"
                },
                "",
            )
            .await;
            // Check an actual prefix of the inserted prompt, not merely that
            // some unrelated element had nonempty text.
            let inserted = page
                .eval(&ui_expression("return editorText(findEditor());"))
                .await?;
            let prefix: String = prompt
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or(prompt)
                .chars()
                .take(24)
                .collect();
            if !inserted.as_str().is_some_and(|text| text.contains(&prefix)) {
                page.diagnostic("text_check_failed", "").await;
                return Err(BrowserError::ComposerUnavailable);
            }
            page.diagnostic("text_verified", "").await;
            // A verification interstitial can appear after the composer was
            // classified as ready, including over an already-rendered page.
            // Re-check the live document immediately before submitting and
            // keep the unsent prompt for the manual-verification flow.
            let pre_submit = self.dom_state(&page).await?;
            page.note_state(&pre_submit).await;
            if let Some(manual) = manual_reason(&pre_submit) {
                *page.manual.lock().await = Some(manual.to_owned());
                page.diagnostic("manual_before_submit", manual).await;
                return Err(BrowserError::Manual(manual));
            }
            let editable = page
                .eval(&ui_expression(
                    r#"const el = findEditor();
                    return !!el && document.activeElement === el;"#,
                ))
                .await?;
            if editable != Value::Bool(true) {
                return Err(page.manual_focus("editor_not_focused").await);
            }
            sleep(interaction::jittered(
                page.pacing.submit_delay,
                page.pacing.submit_jitter,
            ))
            .await;
            // Physical mouse events, rather than DOM .click(), match the
            // physical input that a browser automation click uses. The click
            // is only sent when the button is the topmost element at its own
            // centre, so a challenge overlay or dialog cannot be clicked
            // blindly.
            // The first turn can also render a disabled or missing Send control
            // while the composer hydrates. Never guess that Enter submits.
            let send_ready_deadline = Instant::now() + Duration::from_secs(45);
            let mut attempts = 0;
            let button = loop {
                if page.cancelled.load(Ordering::Acquire) {
                    return Err(BrowserError::Cancelled);
                }
                let candidate = page
                    .eval(&ui_expression(
                        r#"const el = findSendButton();
                        if (!el) return null;
                        const rect = el.getBoundingClientRect();
                        const x = rect.left + rect.width/2;
                        const y = rect.top + rect.height/2;
                        const hit = document.elementFromPoint(x, y);
                        return {x, y, clear: !!hit && (hit === el || el.contains(hit))};"#,
                    ))
                    .await?;
                if candidate.is_object() {
                    break candidate;
                }
                attempts += 1;
                if Instant::now() >= send_ready_deadline {
                    page.diagnostic("send_control_unavailable", "").await;
                    return Err(BrowserError::SendUnavailable);
                }
                if attempts % 8 == 0 {
                    let state = self.dom_state(&page).await?;
                    page.note_state(&state).await;
                    if let Some(manual) = manual_reason(&state) {
                        *page.manual.lock().await = Some(manual.to_owned());
                        page.diagnostic("manual_before_submit", manual).await;
                        return Err(BrowserError::Manual(manual));
                    }
                }
                sleep(Duration::from_millis(250)).await;
            };
            if page.cancelled.load(Ordering::Acquire) {
                return Err(BrowserError::Cancelled);
            }
            if button["clear"] != true {
                page.diagnostic("send_button_obscured", "").await;
                return Err(BrowserError::InteractionBlocked);
            }
            page.require_send_focus().await?;
            let (Some(x), Some(y)) = (button["x"].as_f64(), button["y"].as_f64()) else {
                return Err(BrowserError::SendUnavailable);
            };
            page.diagnostic("send_button_found", "").await;
            // Persist the possible submission before dispatch. A failed click
            // response cannot prove that the browser did not receive the click.
            let pending = PendingReply {
                before,
                started: Instant::now(),
            };
            {
                let mut slot = page.pending_before.lock().await;
                submitted_in_this_call.store(true, Ordering::Release);
                page.submission_attempted.store(true, Ordering::Release);
                page.ever_submitted.store(true, Ordering::Release);
                page.project_confirmed.store(true, Ordering::Release);
                *slot = Some(pending);
            }
            match page.click_at(x, y).await {
                Ok(()) => page.diagnostic("send_mouse_dispatched", "").await,
                Err(error) if retryable_reply_read(&error) => {
                    // The click may have reached Chrome. Observe only, never
                    // repeat input even if its acknowledgement was lost.
                    page.diagnostic("send_dispatch_uncertain", "").await;
                }
                Err(error) => return Err(error),
            }
            pending
        };
        self.poll_reply(
            &page,
            pending,
            before_users,
            before_generating,
            awaiting_ack,
            submitted,
        )
        .await
    }

    async fn poll_reply(
        &self,
        page: &Page,
        pending: PendingReply,
        before_users: u64,
        before_generating: bool,
        mut awaiting_ack: bool,
        submitted: &mut Option<oneshot::Sender<()>>,
    ) -> Result<BrowserReply, BrowserError> {
        // The same pending turn keeps its original deadline across manual
        // resumes. Only an idempotent read of its exact target is retried.
        let before = pending.before;
        let reply_started = pending.started;
        let hard_deadline = reply_started + REPLY_ACTIVE_TIMEOUT;
        let jitter = !page.pacing.settle_jitter.is_zero();
        let mut cadence = interaction::ReplyPolling::default();
        let mut extended = false;
        let mut last = String::new();
        let mut last_count = None;
        let mut previous_generation = None;
        let mut last_generating = None;
        let mut candidate_since = None;
        let mut stable = 0;
        let mut failures = 0_u8;
        let mut last_heartbeat = Instant::now();
        {
            let mut health = page.reply_health.lock().await;
            if health
                .as_ref()
                .is_none_or(|health| health.started != reply_started)
            {
                *health = Some(ReplyPollHealth::new(reply_started));
            }
        }
        loop {
            if page.cancelled.load(Ordering::Acquire) {
                return Err(BrowserError::Cancelled);
            }
            if Instant::now() >= hard_deadline {
                page.diagnostic("reply_timeout", "").await;
                return Err(BrowserError::Timeout);
            }
            if page.transport.is_closed() {
                return Err(BrowserError::AmbiguousSubmission);
            }
            if let Some(health) = page.reply_health.lock().await.as_mut() {
                health.last_attempt = Instant::now();
                health.attempts += 1;
            }
            let read_started = Instant::now();
            let read = tokio::time::timeout_at(hard_deadline, self.dom_state(page));
            tokio::pin!(read);
            // Do not retain the manager startup gate through an indefinitely
            // stalled read: the foreground click is already finished.
            let result = if awaiting_ack {
                tokio::select! {
                    result = &mut read => result,
                    _ = tokio::time::sleep_until(reply_started + page.pacing.submission_ack_timeout) => {
                        awaiting_ack = false;
                        page.diagnostic("submission_ack_timeout", "").await;
                        if let Some(signal) = submitted.take() { let _ = signal.send(()); }
                        read.await
                    }
                }
            } else {
                read.await
            };
            if let Some(health) = page.reply_health.lock().await.as_mut() {
                let elapsed = read_started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                health.last_read_ms = Some(elapsed);
                health.max_read_ms = health.max_read_ms.max(elapsed);
            }
            if page.cancelled.load(Ordering::Acquire) {
                return Err(BrowserError::Cancelled);
            }
            let state = match result {
                Err(_) => {
                    page.diagnostic("reply_timeout", "").await;
                    return Err(BrowserError::Timeout);
                }
                Ok(Ok(state)) => state,
                Ok(Err(error)) if retryable_reply_read(&error) => {
                    failures = failures.saturating_add(1);
                    stable = 0;
                    candidate_since = None;
                    last_count = None;
                    previous_generation = None;
                    let delay = interaction::reply_read_retry_delay(failures, jitter);
                    if let Some(health) = page.reply_health.lock().await.as_mut() {
                        health.consecutive_failures = failures;
                        health.generating = None;
                        if delay.is_some() {
                            health.retries += 1;
                        }
                    }
                    if page.transport.is_closed() {
                        return Err(BrowserError::AmbiguousSubmission);
                    }
                    let Some(delay) = delay else {
                        page.diagnostic("reply_read_exhausted", "").await;
                        return Err(error);
                    };
                    page.diagnostic(
                        match error {
                            BrowserError::Timeout => "reply_read_timeout",
                            BrowserError::Protocol => "reply_read_protocol",
                            _ => "reply_read_unavailable",
                        },
                        "",
                    )
                    .await;
                    page.diagnostic("reply_read_retry", "").await;
                    // Do not block other workers, reconnect the whole browser,
                    // activate the tab, or repeat any input command.
                    tokio::time::sleep_until(hard_deadline.min(Instant::now() + delay)).await;
                    continue;
                }
                Ok(Err(error)) => return Err(error),
            };
            let valid = state["page_kind"] == "chatgpt"
                && state["assistant_count"].as_u64().is_some()
                && state["complete"].is_boolean();
            let generating = valid && state["generating"] == true;
            if let Some(health) = page.reply_health.lock().await.as_mut() {
                health.last_success = Some(Instant::now());
                health.consecutive_failures = 0;
                health.generating = valid.then_some(generating);
                health.used_js_heap_bytes = state["used_js_heap_bytes"].as_u64();
            }
            if failures != 0 {
                page.diagnostic("reply_read_recovered", "").await;
                failures = 0;
            }
            page.note_state(&state).await;
            let elapsed = reply_started.elapsed();
            if last_heartbeat.elapsed() >= REPLY_HEARTBEAT_INTERVAL {
                page.diagnostic("reply_poll_heartbeat", "").await;
                last_heartbeat = Instant::now();
            }
            if let Some(manual) = manual_reason(&state) {
                *page.manual.lock().await = Some(manual.to_owned());
                page.diagnostic("manual_check_after_send", manual).await;
                return Err(BrowserError::Manual(manual));
            }
            *page.manual.lock().await = None;
            if generating {
                last_generating = Some(elapsed);
            }
            let count = state["assistant_count"].as_u64().unwrap_or(0) as usize;
            if awaiting_ack {
                let acknowledged = valid
                    && (count > before
                        || state["user_count"].as_u64().unwrap_or(0) > before_users
                        || (!before_generating && generating));
                if acknowledged || elapsed >= page.pacing.submission_ack_timeout {
                    awaiting_ack = false;
                    page.diagnostic(
                        if acknowledged {
                            "submission_observed"
                        } else {
                            "submission_ack_timeout"
                        },
                        "",
                    )
                    .await;
                    if let Some(signal) = submitted.take() {
                        let _ = signal.send(());
                    }
                }
            }

            let reply = if valid && count > before {
                state["last_text"].as_str().unwrap_or("").trim()
            } else {
                ""
            };
            if reply.len() > MAX_REPLY {
                return Err(BrowserError::TooLarge);
            }
            // A copy button can coexist with a live stop control. Neither
            // transient navigation nor an interrupted read confirms stability.
            let candidate = !reply.is_empty() && !generating && state["complete"] == true;
            let changed = last_count != valid.then_some(count)
                || previous_generation != valid.then_some(generating)
                || reply != last;
            if candidate {
                candidate_since.get_or_insert(elapsed);
            } else {
                candidate_since = None;
            }
            if candidate && !changed {
                stable += 1;
            } else {
                stable = 0;
            }
            last_count = valid.then_some(count);
            previous_generation = valid.then_some(generating);
            last = reply.to_owned();

            if elapsed >= REPLY_ACTIVE_TIMEOUT {
                page.diagnostic("reply_timeout", "").await;
                return Err(BrowserError::Timeout);
            }
            if stable >= 3 {
                *page.pending_before.lock().await = None;
                page.submission_attempted.store(false, Ordering::Release);
                page.diagnostic("reply_completed", "").await;
                let conversation_url = state["url"]
                    .as_str()
                    .filter(|url| url.starts_with("https://chatgpt.com/c/"))
                    .map(str::to_owned);
                return Ok(BrowserReply {
                    content: last,
                    conversation_url,
                });
            }
            let settling = candidate_since
                .is_some_and(|start| elapsed.saturating_sub(start) < REPLY_SETTLE_GRACE);
            if reply_deadline_reached(elapsed, generating || settling, last_generating, candidate) {
                page.diagnostic("reply_timeout", "").await;
                return Err(BrowserError::Timeout);
            }
            if elapsed >= REPLY_SOFT_TIMEOUT && !extended {
                page.diagnostic("reply_generation_continues", "").await;
                extended = true;
            }
            let delay = cadence.delay(awaiting_ack || candidate, changed, jitter);
            tokio::time::sleep_until(hard_deadline.min(Instant::now() + delay)).await;
        }
    }

    async fn dom_state(&self, page: &Page) -> Result<Value, BrowserError> {
        // Never reads cookies/localStorage. Inspect only visible UI controls.
        let expression = ui_expression(&format!(
            r#"// A newly created tab can briefly be about:blank
            // before Chrome commits its requested ChatGPT navigation.
            if (location.href === 'about:blank' ||
                location.href === 'chrome://newtab/' ||
                location.href === 'chrome://new-tab-page/') {{
                return {{external:true, transient:true, page_kind:'initial_blank'}};
            }}
            // Title is bounded metadata, never included in diagnostic records.
            const title = (document.title || '').slice(0, 96);
            if (document.readyState === 'loading') {{
                return {{transient:true, page_kind:'navigation', title}};
            }}
            if (location.origin !== 'https://chatgpt.com' &&
                location.origin !== 'https://chat.openai.com') {{
                const authentication = location.origin === 'https://auth.openai.com' ||
                    location.origin === 'https://login.openai.com';
                return {{external:true, transient:false, title,
                    page_kind:authentication ? 'authentication' : 'external_other'}};
            }}
            const editor = findEditor();
            // Hidden verification/login widgets are common in an authenticated
            // session, so a widget alone only counts when it is visible.
            // Structural Cloudflare markers exist only on an interstitial and
            // can sit under an overlay while the composer is still rendered,
            // so they count regardless of visibility.
            const widget = [...document.querySelectorAll(
                'iframe[src*="challenges.cloudflare.com"], [class*="cf-turnstile"], [id^="cf-chl-widget-"]'
            )].some(isVisible);
            const structural = typeof window._cf_chl_opt !== 'undefined' ||
                !!document.querySelector('#challenge-running, #challenge-form, #challenge-stage, #challenge-error-text');
            const challenge = widget || structural;
            const login = [...document.querySelectorAll(
                '[data-testid="login-button"], a[href*="/auth/login"]'
            )].some(isVisible);
            const assistants = [...document.querySelectorAll({})];
            const last = assistants[assistants.length - 1];
            const content = last?.querySelector('.markdown, [data-message-content], .prose') || last;
            const stop = [...document.querySelectorAll(
                '[data-testid="stop-button"], button[aria-label="Stop"], button[aria-label="Stop generating"], button[aria-label="Interrompi"]'
            )].some(isVisible);
            // Stop visibility takes precedence over any stale turn actions.
            return {{url:location.href, title, page_kind:'chatgpt',
                composer:!!editor, challenge, login,
                user_count:document.querySelectorAll('[data-message-author-role="user"]').length,
                assistant_count:assistants.length, last_text:content?.innerText || '',
                used_js_heap_bytes:performance.memory?.usedJSHeapSize ?? null,
                generating:stop, complete:!stop}};"#,
            json!(ASSISTANTS)
        ));
        page.eval(&expression).await
    }

    /// A completion callback already contains the trusted-by-transport but
    /// unverified agent result. Stop the old poller without clicking ChatGPT's
    /// Stop button or destroying its visible conversation tab.
    pub async fn complete(&self, id: &str) -> Result<(), BrowserError> {
        let page = self.page(id).await?;
        page.cancelled.store(true, Ordering::Relaxed);
        *page.pending_before.lock().await = None;
        page.submission_attempted.store(false, Ordering::Release);
        Ok(())
    }

    pub async fn cancel(&self, id: &str) -> Result<(), BrowserError> {
        let page = self.page(id).await?;
        page.cancelled.store(true, Ordering::Relaxed);
        // Interrupt visible generation if possible; do not close the shared Chrome process.
        let _ = page.eval("(() => { const b=document.querySelector('[data-testid=stop-button]'); if(b) b.click(); return true })()").await;
        Ok(())
    }

    pub async fn close(&self, id: &str) -> Result<(), BrowserError> {
        // ChromeDriver selects the window to close, potentially activating it.
        // Do not steal focus from another worker between input and submission.
        let _foreground_guard = self.inner.foreground_lock.lock().await;
        if let Some(page) = self.inner.pages.lock().await.remove(id) {
            page.cancelled.store(true, Ordering::Release);
            page.transport.close().await.map_err(BrowserError::from)?;
        }
        Ok(())
    }
}
/// Restrict optional development scopes to an exact loopback HTTP origin.
/// Localhost, 127.0.0.1 and [::1] are otherwise supported by default;
/// LAN/private IPs, aliases and other intranet addresses remain forbidden.
fn local_dev_origin(input: &str) -> Result<reqwest::Url, BrowserError> {
    if input.len() > 200 || input.bytes().any(|b| b.is_ascii_control()) {
        return Err(BrowserError::InvalidDevOrigin);
    }
    let url = loopback_url(input).map_err(|_| BrowserError::InvalidDevOrigin)?;
    if url.scheme() != "http"
        || url.port().is_none()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(BrowserError::InvalidDevOrigin);
    }
    Ok(url)
}

/// Permit ordinary development servers bound to the local machine without a
/// startup flag. Match only canonical loopback host spellings; never infer
/// trust from private networks, DNS aliases or an unvalidated redirect.
fn loopback_url(input: &str) -> Result<reqwest::Url, BrowserError> {
    if input.len() > 2048 || input.bytes().any(|b| b.is_ascii_control()) {
        return Err(BrowserError::UnsafeUrl);
    }
    let url = reqwest::Url::parse(input).map_err(|_| BrowserError::UnsafeUrl)?;
    if !matches!(url.scheme(), "http" | "https")
        || !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(BrowserError::UnsafeUrl);
    }
    Ok(url)
}

fn public_https_url(input: &str) -> Result<reqwest::Url, BrowserError> {
    if input.len() > 2048 || input.bytes().any(|b| b.is_ascii_control()) {
        return Err(BrowserError::UnsafeUrl);
    }
    let url = reqwest::Url::parse(input).map_err(|_| BrowserError::UnsafeUrl)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err(BrowserError::UnsafeUrl);
    }
    let host = url.host_str().ok_or(BrowserError::UnsafeUrl)?;
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Err(BrowserError::UnsafeUrl);
    }
    let host = host.to_ascii_lowercase();
    if !host.contains('.')
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return Err(BrowserError::UnsafeUrl);
    }
    Ok(url)
}

/// Map one ChromeDriver browser-log entry to a bounded console record.
/// Chrome includes the page URL in log text; redact URL-shaped tokens before
/// the value can reach MCP output.
fn browser_log_entry(entry: &Value) -> Option<BrowserConsoleEntry> {
    let kind = entry["level"].as_str().unwrap_or("log");
    let message = entry["message"].as_str()?;
    if message.is_empty() {
        return None;
    }
    let message = message
        .split_whitespace()
        .map(|token| {
            if token.starts_with("http://")
                || token.starts_with("https://")
                || token.starts_with("ws://")
                || token.starts_with("wss://")
            {
                "[url]"
            } else {
                token
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if message.is_empty() {
        return None;
    }
    Some(BrowserConsoleEntry {
        kind: kind.chars().take(32).collect(),
        message: message.chars().take(300).collect(),
    })
}

fn safe_id(id: &str) -> bool {
    (5..=48).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PagePhase {
    Ready,
    Navigation,
    Authentication,
    Verification,
    Unavailable,
}

impl PagePhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Navigation => "navigation",
            Self::Authentication => "authentication",
            Self::Verification => "verification",
            Self::Unavailable => "unavailable",
        }
    }
}

fn verification_title(title: &str) -> bool {
    // Some Cloudflare interstitials show no visible Turnstile element. The
    // page title is localized, so match the known title cores rather than only
    // the English spelling. Trailing dots/ellipses are presentation.
    let title = title.trim().to_lowercase();
    let title = title
        .trim_end_matches(['.', '…', '!', ' '])
        .trim_end()
        .to_owned();
    if title.starts_with("attention required") {
        return true;
    }
    const CORES: &[&str] = &[
        "just a moment",
        "einen moment",
        "un instant",
        "un momento",
        "um momento",
        "een ogenblik geduld",
        "минуточку",
        "минутку",
        "пожалуйста, подождите",
        "хвилинку",
        "chwileczkę",
        "chvilku strpení",
        "bir dakika",
        "o clipă",
        "μια στιγμή",
        "少し時間がかかります",
        "잠시만요",
        "잠시 기다려주세요",
        "请稍候",
        "請稍候",
        "เดี๋ยวก่อน",
        "vui lòng chờ",
        "chờ một chút",
        "tunggu sebentar",
        "لحظة من فضلك",
        "الرجاء الانتظار",
        "רק רגע",
        "ett ögonblick",
        "et øjeblik",
        "et øyeblikk",
        "hetkinen",
        "pikainen hetki",
        "egy pillanat",
        "моля, изчакайте",
    ];
    CORES.iter().any(|core| title == *core)
}

fn page_phase(state: &Value) -> PagePhase {
    // A verification interstitial can also appear on an auth redirect.
    if state["challenge"] == true
        || (state["composer"] != true && state["title"].as_str().is_some_and(verification_title))
    {
        return PagePhase::Verification;
    }
    if state["page_kind"] == "authentication" {
        return PagePhase::Authentication;
    }
    if state["external"] == true && state["transient"] != true {
        return PagePhase::Unavailable;
    }
    if state["composer"] == true {
        // A login link can coexist with a functioning composer.
        return PagePhase::Ready;
    }
    if state["login"] == true {
        return PagePhase::Authentication;
    }
    if state["transient"] == true {
        return PagePhase::Navigation;
    }
    PagePhase::Unavailable
}

fn manual_reason(state: &Value) -> Option<&'static str> {
    match page_phase(state) {
        PagePhase::Authentication => Some("authentication"),
        PagePhase::Verification => Some("verification"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use novagpt_browser_driver::undetected::{WebDriverClient, WebDriverSession};
    use std::{sync::Arc, time::Duration};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        sync::Mutex,
        time::timeout,
    };

    #[test]
    fn reply_timeout_allows_live_generation_but_remains_bounded() {
        assert!(!reply_timed_out(Duration::from_secs(299), false));
        assert!(reply_timed_out(Duration::from_secs(300), false));
        // A real screenshot showed both workers still generating at 300 s.
        assert!(!reply_timed_out(Duration::from_secs(300), true));
        assert!(!reply_timed_out(Duration::from_secs(900), true));
        assert!(!reply_timed_out(Duration::from_secs(3599), true));
        assert!(reply_timed_out(Duration::from_secs(3600), true));
        assert!(reply_timed_out(Duration::from_secs(3601), false));
    }

    #[test]
    fn manual_checks_are_never_bypassed() {
        assert_eq!(
            manual_reason(&json!({"challenge":true,"composer":true})),
            Some("verification")
        );
        assert_eq!(
            manual_reason(&json!({"composer":false,"login":true})),
            Some("authentication")
        );
        assert_eq!(
            manual_reason(&json!({"composer":true,"challenge":false,"login":false})),
            None
        );
        assert_eq!(
            manual_reason(&json!({"composer":true,"challenge":false,"login":true})),
            None
        );
        assert_eq!(
            manual_reason(&json!({"external":true,"page_kind":"authentication"})),
            Some("authentication")
        );
        assert_eq!(
            manual_reason(&json!({"external":true,"page_kind":"external_other"})),
            None
        );
        assert_eq!(
            manual_reason(&json!({"composer":true,"challenge":true,"login":false})),
            Some("verification")
        );
    }

    #[test]
    fn interstitial_authentication_and_navigation_are_distinct() {
        for title in [
            "Just a moment...",
            "Just a moment…",
            " ATTENTION REQUIRED! | CLOUDFLARE ",
            "Un momento...",
            "Einen Moment…",
            "Un instant...",
            "请稍候…",
        ] {
            let state = json!({"page_kind":"chatgpt", "title":title, "composer":false});
            assert_eq!(page_phase(&state), PagePhase::Verification);
            assert_eq!(manual_reason(&state), Some("verification"));
        }
        assert_eq!(
            page_phase(
                &json!({"page_kind":"chatgpt", "title":"Just a moment...", "composer":true})
            ),
            PagePhase::Ready,
            "a conversation title alone must not block a working composer"
        );
        assert_eq!(
            page_phase(&json!({"page_kind":"authentication", "external":true})),
            PagePhase::Authentication
        );
        assert_eq!(
            page_phase(&json!({"page_kind":"initial_blank", "external":true, "transient":true})),
            PagePhase::Navigation
        );
        assert_eq!(
            page_phase(&json!({"page_kind":"navigation", "transient":true})),
            PagePhase::Navigation
        );
        assert_eq!(
            page_phase(&json!({"page_kind":"chatgpt", "composer":false, "login":false})),
            PagePhase::Unavailable,
            "a missing composer is not proof of logout"
        );
        assert_eq!(
            page_phase(&json!({"page_kind":"external_other", "external":true})),
            PagePhase::Unavailable,
            "an unfamiliar external URL is not evidence of verification"
        );
        assert_eq!(
            page_phase(&json!({"page_kind":"chatgpt", "challenge":true, "composer":true})),
            PagePhase::Verification,
            "a visible challenge takes priority over an editor"
        );
    }

    #[test]
    fn verification_titles_cover_localized_interstitials_without_false_positives() {
        for title in [
            "Just a moment...",
            "Un momento…",
            "Einen Moment...",
            "Un instant...",
            "Um momento...",
            "Een ogenblik geduld...",
            "Минуточку…",
        ] {
            assert!(verification_title(title), "{title}");
        }
        for title in ["ChatGPT", "Just a moment in history", "Ace Blocker", ""] {
            assert!(!verification_title(title), "{title}");
        }
        assert_eq!(
            page_phase(&json!({
                "page_kind":"chatgpt", "title":"ChatGPT", "composer":true,
                "challenge":true, "login":false
            })),
            PagePhase::Verification,
            "structural Cloudflare markers take priority over a rendered composer"
        );
    }

    #[test]
    fn ui_adapter_discovers_editable_textboxes_and_requires_visible_controls() {
        let expression = ui_expression("return !!findEditor() && !!findSendButton();");
        assert!(expression.contains("[role='textbox'][contenteditable='true']"));
        assert!(expression.contains("isContentEditable"));
        assert!(expression.contains("data-testid") && expression.contains("send-button"));
        assert!(expression.contains("rect.width <= 0"));
    }

    #[test]
    fn browser_only_accepts_public_https_urls_without_credentials() {
        for allowed in [
            "https://example.org/",
            "https://www.rust-lang.org/learn",
            "https://chatgpt.com/",
        ] {
            assert!(public_https_url(allowed).is_ok(), "{allowed}");
        }
        for denied in [
            "http://example.org",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://127.0.0.1/",
            "https://192.168.1.2/",
            "https://[::1]/",
            "https://localhost/",
            "https://host.local/",
            "https://services.internal/",
            "https://intranet/",
            "https://user:secret@example.org/",
            "https://example.org:444/",
            "https://example.org/\nheader",
        ] {
            assert!(public_https_url(denied).is_err(), "{denied}");
        }
    }

    fn public_browser() -> ChatGptBrowser {
        let executable = tempfile::NamedTempFile::new().unwrap();
        let root = tempfile::tempdir().unwrap();
        ChatGptBrowser::new(executable.path(), root.path().join("profile")).unwrap()
    }

    #[test]
    fn loopback_navigation_is_available_by_default_and_other_local_hosts_are_denied() {
        let browser = public_browser();
        for allowed in [
            "https://example.org/app",
            "http://localhost:5173/",
            "http://localhost:5173/dashboard?tab=1",
            "http://127.0.0.1:3000/",
            "http://[::1]:5173/",
            "http://localhost/",
            "https://localhost:8443/",
            "https://[::1]:8443/",
        ] {
            assert!(browser.approved_url(allowed).is_ok(), "{allowed}");
        }
        for denied in [
            "http://192.168.1.5:3000/",
            "http://127.0.0.2:3000/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1:8080/",
            "http://localhost.evil.example:5173/",
            "http://dev.localhost:5173/",
            "http://user:password@localhost:5173/",
            "http://localhost:5173/\nheader",
            "ftp://localhost:5173/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://intranet/",
            "https://private.local/",
        ] {
            assert!(browser.approved_url(denied).is_err(), "{denied}");
        }
    }

    #[test]
    fn optional_dev_origin_restricts_to_exact_scheme_host_and_port() {
        let browser = public_browser();
        for invalid in [
            "http://192.168.1.5:3000",
            "http://localhost",
            "https://localhost:3000",
            "http://localhost:3000/secret",
            "http://localhost:3000/?key=secret",
            "http://user:password@localhost:3000",
            "http://localhost:3000#fragment",
        ] {
            assert!(local_dev_origin(invalid).is_err(), "{invalid}");
        }
        let browser = browser.with_dev_origin("http://127.0.0.1:3000").unwrap();
        for allowed in [
            "https://example.org/",
            "http://127.0.0.1:3000/",
            "http://127.0.0.1:3000/dashboard?tab=1",
        ] {
            assert!(browser.approved_url(allowed).is_ok(), "{allowed}");
        }
        for denied in [
            "http://127.0.0.1:3001/",
            "http://localhost:3000/",
            "https://127.0.0.1:3000/",
            "http://[::1]:3000/",
            "http://127.0.0.2:3000/",
            "http://169.254.169.254:3000/",
            "http://user:secret@127.0.0.1:3000/",
            "file:///etc/passwd",
        ] {
            assert!(browser.approved_url(denied).is_err(), "{denied}");
        }
        for invalid in ["", "   ", "\n", &"a".repeat(513)] {
            assert!(browsing::validate_selector(invalid).is_err());
        }
    }

    #[test]
    fn console_entries_are_bounded_and_redact_urls() {
        let entry = browser_log_entry(&json!({
            "level":"SEVERE",
            "message":"https://example.org/api?token=sensitive fixture failure"
        }))
        .unwrap();
        assert_eq!(entry.kind, "SEVERE");
        assert!(entry.message.contains("fixture failure"));
        assert!(!entry.message.contains("token=sensitive"));
        assert!(!entry.message.contains("https://"));
        let long = "x".repeat(1000);
        let entry = browser_log_entry(&json!({"level":"INFO","message":long})).unwrap();
        assert_eq!(entry.message.len(), 300);
        assert!(browser_log_entry(&json!({"level":"INFO"})).is_none());
        assert!(browser_log_entry(&json!({"level":"INFO","message":""})).is_none());
    }

    #[test]
    fn id_validation_is_safe() {
        assert!(safe_id("agent-abcdef01"));
        assert!(!safe_id("../secret"));
    }

    #[derive(Default)]
    struct MockState {
        post_send_read_errors: usize,
        post_send_reads_failed: usize,
        send_releases: usize,
        handles: Vec<String>,
        current: String,
        next_handle: usize,
        polls: usize,
        initial_blank: usize,
        verified: bool,
        reply_ready: bool,
        hold_reply: bool,
        ack_via_generation_only: bool,
        focus_loss_after_input: usize,
        generating: bool,
        inserted: usize,
        inserted_text: String,
        keys: usize,
        shift_enters: usize,
        submit_enters: usize,
        not_visible: bool,
        not_focused: bool,
        obscured: bool,
        send_missing: bool,
        pressed: bool,
        released: bool,
        clicks: usize,
        url: String,
        /// URL reported by the page DOM, independently of the WebDriver tab URL.
        chat_url: String,
        project_ui_enabled: bool,
        project_exists: bool,
        project_hidden: bool,
        project_ambiguous: bool,
        project_expansions: usize,
        project_ui_missing: bool,
        project_verification: bool,
        project_creations: usize,
        project_keyboard_activations: usize,
        project_navigations: usize,
        project_pending: String,
        project_draft: String,
        logs: Vec<Value>,
        cdp: Vec<String>,
    }

    async fn spawn_mock() -> (u16, Arc<Mutex<MockState>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(MockState {
            handles: vec!["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()],
            current: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            url: "about:blank".into(),
            ..Default::default()
        }));
        let shared = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                let state = shared.clone();
                tokio::spawn(async move {
                    let (read, mut write) = socket.into_split();
                    let mut reader = BufReader::new(read);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        if line.trim().is_empty() {
                            continue;
                        }
                        let mut parts = line.split_whitespace();
                        let method = parts.next().unwrap_or("").to_owned();
                        let path = parts.next().unwrap_or("").to_owned();
                        let mut content_length = 0_usize;
                        loop {
                            let mut header = String::new();
                            if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
                                return;
                            }
                            if header == "\r\n" || header == "\n" {
                                break;
                            }
                            if let Some((name, value)) = header.split_once(':')
                                && name.eq_ignore_ascii_case("content-length")
                            {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0_u8; content_length.min(1024 * 1024)];
                        if content_length > 0 {
                            let _ = reader.read_exact(&mut body).await;
                        }
                        let (status, value) = route(&method, &path, &body, &state).await;
                        let mut encoded = serde_json::to_vec(&value).unwrap_or_default();
                        encoded.push(b'\n');
                        let head = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                            encoded.len()
                        );
                        if write.write_all(head.as_bytes()).await.is_err()
                            || write.write_all(&encoded).await.is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        (port, state, task)
    }

    async fn route(
        method: &str,
        path: &str,
        body: &[u8],
        state: &Arc<Mutex<MockState>>,
    ) -> (u16, Value) {
        let mut state = state.lock().await;
        let session = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        if method == "POST" && path == "/session" {
            return (
                200,
                json!({"value":{"sessionId":session,"capabilities":{}}}),
            );
        }
        if method == "GET" && path.ends_with("/window/handles") {
            return (200, json!({"value":state.handles.clone()}));
        }
        if method == "POST" && path.ends_with("/window/new") {
            state.next_handle += 1;
            let handle = format!("{:032x}", state.next_handle + 0xaa);
            state.handles.push(handle.clone());
            state.current = handle;
            return (200, json!({"value":{"handle":state.current,"type":"tab"}}));
        }
        if method == "POST" && path.ends_with("/window") {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let Some(handle) = parsed["handle"].as_str() else {
                return (400, json!({"value":{"error":"invalid argument"}}));
            };
            if !state.handles.iter().any(|known| known == handle) {
                return (404, json!({"value":{"error":"no such window"}}));
            }
            state.current = handle.to_owned();
            return (200, json!({"value":null}));
        }
        if method == "GET" && path.ends_with("/window") {
            return (200, json!({"value":state.current}));
        }
        if method == "GET" && path.ends_with("/url") {
            return (200, json!({"value":state.url}));
        }
        if method == "POST" && path.ends_with("/url") {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            state.url = parsed["url"].as_str().unwrap_or("about:blank").to_owned();
            state.project_navigations += 1;
            return (200, json!({"value":null}));
        }
        if method == "POST" && path.ends_with("/timeouts") {
            return (200, json!({"value":null}));
        }
        if state.project_ui_enabled && method == "POST" && path.ends_with("/element") {
            return (
                200,
                json!({"value":{"element-6066-11e4-a52e-4f735466cecf":"11111111-2222-3333-4444-555555555555"}}),
            );
        }
        if state.project_ui_enabled
            && method == "POST"
            && path.contains("/element/")
            && path.ends_with("/click")
        {
            match state.project_pending.as_str() {
                "expand-list" => {
                    state.project_hidden = false;
                    state.project_expansions += 1;
                }
                "create-project" if state.project_draft == project_setup::NAME => {
                    state.project_exists = true;
                    state.project_creations += 1;
                    state.url = "https://chatgpt.com/g/g-p-fixture/project".into();
                }
                _ => {}
            }
            return (200, json!({"value":null}));
        }
        if state.project_ui_enabled
            && method == "POST"
            && path.contains("/element/")
            && path.ends_with("/value")
        {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            if parsed["text"] == "\u{E007}" && state.project_pending == "new-project" {
                state.project_keyboard_activations += 1;
            } else {
                state.project_draft = parsed["text"].as_str().unwrap_or_default().to_owned();
            }
            return (200, json!({"value":null}));
        }
        if method == "POST" && path.ends_with("/execute/sync") {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let script = parsed["script"].as_str().unwrap_or("");
            let value = if state.project_ui_enabled
                && script.contains("data-novagpt-subagent-project-target")
            {
                let action = parsed["args"][0].as_str().unwrap_or_default();
                let kind = if state.project_verification {
                    "verification"
                } else if state.project_ui_missing {
                    "missing"
                } else {
                    match action {
                        "existing" if state.project_ambiguous => "ambiguous",
                        "existing" if state.project_hidden => "expand-list",
                        "existing" if state.project_exists => "link",
                        "existing" => "absent",
                        "new-project" if !state.project_exists => "control",
                        "name-input" | "create-project" if !state.project_exists => "control",
                        "verify"
                            if state.project_exists
                                && state.url == "https://chatgpt.com/g/g-p-fixture/project" =>
                        {
                            "verified"
                        }
                        _ => "missing",
                    }
                };
                state.project_pending = match action {
                    "existing" if kind == "expand-list" => kind.into(),
                    "new-project" if kind == "control" => "new-project".into(),
                    "name-input" if kind == "control" => "name-input".into(),
                    "create-project" if kind == "control" => "create-project".into(),
                    _ => String::new(),
                };
                if kind == "link" {
                    json!({"kind":kind,"href":"https://chatgpt.com/g/g-p-fixture/project"})
                } else {
                    json!({"kind":kind})
                }
            } else if script.contains("assistant_count:assistants.length") {
                state.polls += 1;
                if state.released && state.post_send_read_errors > 0 {
                    state.post_send_read_errors -= 1;
                    state.post_send_reads_failed += 1;
                    return (
                        500,
                        json!({"value":{"error":"script timeout","message":"fixture read error"}}),
                    );
                }
                if state.polls <= state.initial_blank {
                    json!({"external":true,"transient":true,"page_kind":"initial_blank"})
                } else if !state.verified {
                    json!({"page_kind":"chatgpt","title":"Just a moment...",
                        "composer":false,"challenge":false,"login":false})
                } else if state.reply_ready {
                    json!({"url":"https://chatgpt.com/c/mock","page_kind":"chatgpt",
                        "composer":true,"challenge":false,"login":false,
                        "assistant_count":1,"last_text":"Fixture answer","complete":true,
                        "preflight_idle":!state.generating})
                } else {
                    let home = if state.chat_url.is_empty() {
                        "https://chatgpt.com/"
                    } else {
                        state.chat_url.as_str()
                    };
                    json!({"url":home,"page_kind":"chatgpt",
                        "composer":true,"challenge":false,"login":false,
                        "user_count":usize::from(state.released && !state.ack_via_generation_only),
                        "generating":state.released && state.ack_via_generation_only,
                        "assistant_count":0,"last_text":"","complete":!(state.released && state.ack_via_generation_only),
                        "preflight_idle":!state.generating})
                }
            } else if script.contains("document.activeElement === el") {
                json!(true)
            } else if script.contains("return editorText(findEditor())") {
                json!(state.inserted_text)
            } else if script.contains("elementFromPoint") {
                if state.send_missing {
                    Value::Null
                } else {
                    json!({"x":100.0,"y":40.0,"clear":!state.obscured})
                }
            } else if script.contains("document.visibilityState") {
                let transient_loss =
                    (state.keys > 0 || state.inserted > 0) && state.focus_loss_after_input > 0;
                if transient_loss {
                    state.focus_loss_after_input -= 1;
                }
                json!({"visible":!state.not_visible,"focused":!state.not_focused && !transient_loss})
            } else if script.contains("ready:document.readyState") {
                json!({"url":state.url,"ready":"complete"})
            } else if script.contains("document.body?.innerText") {
                json!({"url":"http://localhost:5173/","title":"Ace Blocker",
                    "text":"Configure once. Hold the line."})
            } else if script.contains("broken_images:") {
                json!({"url":"http://localhost:5173/","title":"Fixture",
                    "viewport_width":800,"viewport_height":600,
                    "document_width":801,"broken_images":1,
                    "headings":["Fixture heading"],
                    "controls":[{"tag":"button","label":"Save","selector":"#save"}]})
            } else if script.contains("url:location.href,width:innerWidth") {
                json!({"url":state.url,"width":800,"height":600})
            } else if script.contains("location.href") {
                json!(state.url)
            } else {
                Value::Null
            };
            return (200, json!({"value":value}));
        }
        if method == "POST" && path.ends_with("/goog/cdp/execute") {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let command = parsed["cmd"].as_str().unwrap_or("");
            state.cdp.push(command.to_owned());
            let params = &parsed["params"];
            return match command {
                "Input.insertText" => {
                    state.inserted += 1;
                    state.inserted_text = params["text"].as_str().unwrap_or("").to_owned();
                    (200, json!({"value":{}}))
                }
                "Input.dispatchMouseEvent" => {
                    if params["type"] == "mousePressed" {
                        state.pressed = true;
                    } else if params["type"] == "mouseReleased" {
                        state.released = state.pressed;
                        if state.released {
                            state.send_releases += 1;
                        }
                        state.reply_ready = state.released && !state.hold_reply;
                    }
                    state.clicks += 1;
                    (200, json!({"value":{}}))
                }
                "Input.dispatchKeyEvent" => {
                    if params["type"] == "keyDown" {
                        state.keys += 1;
                        if params["key"] == "Enter" {
                            if params["modifiers"].as_u64() == Some(8) {
                                state.shift_enters += 1;
                                state.inserted_text.push('\n');
                            } else {
                                state.submit_enters += 1;
                            }
                        } else if let Some(text) = params["text"].as_str() {
                            state.inserted_text.push_str(text);
                        }
                    }
                    (200, json!({"value":{}}))
                }
                "Page.navigate" => {
                    state.url = params["url"].as_str().unwrap_or("about:blank").to_owned();
                    (200, json!({"value":{}}))
                }
                "Page.captureScreenshot" => (
                    200,
                    json!({"value":{"data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4//8/AwAI/AL+XvCuXwAAAABJRU5ErkJggg=="}}),
                ),
                "Page.enable"
                | "Page.bringToFront"
                | "Log.enable"
                | "Network.enable"
                | "Emulation.setDeviceMetricsOverride" => (200, json!({"value":{}})),
                "Runtime.evaluate" => (200, json!({"value":{"result":{"value":Value::Null}}})),
                _ => (404, json!({"value":{"error":"unknown command"}})),
            };
        }
        if method == "POST" && path.ends_with("/se/log") {
            return (200, json!({"value":state.logs.clone()}));
        }
        if method == "GET" && path.ends_with("/screenshot") {
            return (
                200,
                json!({"value":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4//8/AwAI/AL+XvCuXwAAAABJRU5ErkJggg=="}),
            );
        }
        if method == "DELETE" && path.ends_with("/window") {
            let current = state.current.clone();
            state.handles.retain(|handle| handle != &current);
            return (200, json!({"value":null}));
        }
        if method == "DELETE" && path.starts_with("/session/") {
            return (200, json!({"value":null}));
        }
        (404, json!({"value":{"error":"unknown command"}}))
    }

    async fn test_session(port: u16) -> WebDriverSession {
        let client = WebDriverClient::new(port).expect("client");
        WebDriverSession::create(client, json!({"browserName":"chrome"}))
            .await
            .expect("session")
    }

    #[tokio::test]
    async fn cancelled_shutdown_closes_admission_and_can_be_retried() {
        let (port, _, server) = spawn_mock().await;
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        let foreground = browser.inner.foreground_lock.lock().await;
        let copy = browser.clone();
        let task = tokio::spawn(async move { copy.shutdown().await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !browser.inner.stopping.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(browser.inner.runtime.lock().await.is_some());
        assert!(matches!(
            browser.chrome().await,
            Err(BrowserError::Cancelled)
        ));
        drop(foreground);
        browser.shutdown().await;
        assert!(browser.inner.runtime.lock().await.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn stale_generation_is_coalesced_and_shutdown_is_terminal() {
        let (port, _, server) = spawn_mock().await;
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        let driver = browser.inner.runtime.lock().await.clone().unwrap();
        let epoch = driver.epoch();
        // A recovery request issued before the current generation cannot
        // invalidate the current session or start a new process.
        assert_eq!(driver.reconnect_if_epoch(epoch - 1).await.unwrap(), epoch);
        assert!(driver.session().await.is_ok());
        browser.shutdown().await;
        assert!(matches!(
            driver.reconnect_if_epoch(epoch).await,
            Err(UpstreamError::Cancelled)
        ));
        assert!(matches!(
            browser.open("worker-after-stop").await,
            Err(BrowserError::Cancelled)
        ));
        assert!(matches!(
            browser.browse_open().await,
            Err(BrowserError::Cancelled)
        ));
        assert!(browser.inner.runtime.lock().await.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn foreground_composition_blocks_competing_tab_creation() {
        let (port, state, server) = spawn_mock().await;
        state.lock().await.verified = true;
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-one").await.expect("first tab");

        // Hold the same foreground gate that protects focus, input and send.
        // Neither a second tab nor a prompt may activate Chrome until it is
        // released. Background reads are intentionally not part of this gate.
        let foreground = browser.inner.foreground_lock.lock().await;
        let first = browser.clone();
        let sending = tokio::spawn(async move { first.send("agent-one", "First prompt").await });
        let second = browser.clone();
        let opening = tokio::spawn(async move { second.open("agent-two").await });
        let third = browser.clone();
        let opening_three = tokio::spawn(async move { third.open("agent-three").await });
        let fourth = browser.clone();
        let opening_four = tokio::spawn(async move { fourth.open("agent-four").await });
        tokio::task::yield_now().await;
        sleep(Duration::from_millis(80)).await;
        {
            let mock = state.lock().await;
            assert_eq!(mock.handles.len(), 2, "opening another tab must wait");
            assert!(
                !mock.cdp.iter().any(|cmd| cmd == "Page.bringToFront"),
                "the first worker must wait before raising its tab"
            );
        }
        drop(foreground);

        let reply = timeout(Duration::from_secs(8), sending)
            .await
            .expect("send deadline")
            .expect("send task")
            .expect("send");
        assert_eq!(reply.content, "Fixture answer");
        for opening in [opening, opening_three, opening_four] {
            timeout(Duration::from_secs(8), opening)
                .await
                .expect("open deadline")
                .expect("open task")
                .expect("worker tab");
        }
        let mock = state.lock().await;
        assert_eq!(mock.handles.len(), 5, "all four worker tabs remain open");
        assert!(
            mock.cdp.iter().any(|cmd| cmd == "Page.bringToFront"),
            "worker input must eventually raise its own tab"
        );
        drop(mock);

        // Closing a worker tab also selects it in ChromeDriver; it must not
        // interrupt another worker that currently owns the foreground.
        let foreground = browser.inner.foreground_lock.lock().await;
        let closing_browser = browser.clone();
        let closing = tokio::spawn(async move { closing_browser.close("agent-two").await });
        tokio::task::yield_now().await;
        sleep(Duration::from_millis(80)).await;
        assert_eq!(state.lock().await.handles.len(), 5, "close must wait");
        drop(foreground);
        timeout(Duration::from_secs(8), closing)
            .await
            .expect("close deadline")
            .expect("close task")
            .expect("close tab");
        assert_eq!(state.lock().await.handles.len(), 4);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn user_can_show_owned_subagent_chrome_without_changing_tabs() {
        let (port, state, server) = spawn_mock().await;
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-visible").await.expect("agent tab");
        let before = state.lock().await.handles.clone();
        browser
            .show_subagent_chrome()
            .await
            .expect("raise existing tab");
        assert_eq!(state.lock().await.handles, before);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn first_send_waits_for_delayed_control_instead_of_enter() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.verified = true;
            mock.send_missing = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-sendwait").await.expect("open");
        let child = browser.clone();
        let sending =
            tokio::spawn(
                async move { child.send("agent-sendwait", "Read only first prompt").await },
            );
        tokio::time::sleep(Duration::from_millis(2300)).await;
        {
            let mock = state.lock().await;
            assert_eq!(mock.clicks, 0);
            assert_eq!(mock.submit_enters, 0, "missing Send cannot submit by Enter");
            assert!(!mock.reply_ready);
        }
        state.lock().await.send_missing = false;
        let reply = timeout(Duration::from_secs(8), sending)
            .await
            .expect("send settled")
            .expect("join")
            .expect("result");
        assert_eq!(reply.content, "Fixture answer");
        assert!(state.lock().await.released, "real Send was clicked");
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn owned_tab_observation_refuses_replaced_page() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{accept_async, tungstenite::Message};
        let (port, _, driver) = spawn_mock().await;
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("owned-test").await.unwrap();
        assert!(
            browser.owned_chat_tab("owned-test").await.is_err(),
            "no CDP, no lease"
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let target = {
            let mut pages = browser.inner.pages.lock().await;
            let page = Arc::get_mut(pages.get_mut("owned-test").unwrap()).unwrap();
            let handle = page.transport.handle().to_owned();
            page.background = Some(BackgroundTarget::new(port, &handle).unwrap());
            page.ever_submitted.store(true, Ordering::Release);
            handle
                .strip_prefix("CDwindow-")
                .unwrap_or(&handle)
                .to_owned()
        };
        let marker = "a".repeat(64);
        let expected = marker.clone();
        let cdp = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("GET /json/list "));
            loop {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            let body = json!([{"id":target,"type":"page","webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/{target}")}]).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            drop(reader);
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(socket).await.unwrap();
            let msg = ws.next().await.unwrap().unwrap();
            let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(req["method"], "Runtime.evaluate");
            assert!(
                req["params"]["expression"]
                    .as_str()
                    .unwrap()
                    .contains(&expected)
            );
            let body = json!({"id":req["id"],"result":{"result":{"value":{"url":"https://chatgpt.com/c/fixture","marker_present":true}}}});
            ws.send(Message::Text(body.to_string().into()))
                .await
                .unwrap();
        });
        let lease = browser.owned_chat_tab("owned-test").await.unwrap();
        let observed = lease.observe(&marker).await.unwrap();
        assert!(observed.marker_present);
        assert_eq!(observed.url, "https://chatgpt.com/c/fixture");
        cdp.await.unwrap();
        let original = browser
            .inner
            .pages
            .lock()
            .await
            .remove("owned-test")
            .unwrap();
        browser.open("owned-test").await.unwrap();
        // Original still alive, but the ID now maps to a different allocation.
        assert!(matches!(
            lease.observe(&marker).await,
            Err(BrowserError::Unavailable)
        ));
        drop(original);
        browser.shutdown().await;
        driver.abort();
    }

    #[tokio::test]
    async fn subagent_send_uses_native_state_and_cdp_input() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut state = state.lock().await;
            state.initial_blank = 2;
            state.verified = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-test123").await.expect("open");
        let reply = timeout(
            Duration::from_secs(8),
            browser.send("agent-test123", "Fixture prompt"),
        )
        .await
        .expect("send timeout")
        .expect("send result");
        assert_eq!(reply.content, "Fixture answer");
        assert_eq!(
            reply.conversation_url.as_deref(),
            Some("https://chatgpt.com/c/mock")
        );
        let diagnostics = browser.diagnostics(Some("agent-test123")).await;
        assert_eq!(diagnostics.last_step.as_deref(), Some("reply_completed"));
        assert!(
            diagnostics
                .recent_events
                .iter()
                .any(|e| e == "composer_ready")
        );
        assert!(
            diagnostics
                .recent_events
                .iter()
                .any(|e| e == "text_verified")
        );
        assert!(
            diagnostics
                .recent_events
                .iter()
                .any(|e| e == "tab_interactive")
        );
        assert!(
            diagnostics
                .recent_events
                .iter()
                .any(|e| e == "text_input_typed")
        );
        assert!(
            diagnostics
                .recent_events
                .iter()
                .any(|e| e == "send_mouse_dispatched")
        );
        let serialized = serde_json::to_string(&diagnostics).expect("json");
        assert!(!serialized.contains("Fixture prompt"));
        assert!(!serialized.contains("Fixture answer"));
        assert!(!serialized.contains("https://chatgpt.com/c/mock"));
        let state = state.lock().await;
        assert_eq!(state.inserted, 0, "short ASCII prompts are typed");
        assert!(
            state.keys >= 14,
            "one key-down per character: {}",
            state.keys
        );
        assert!(state.released);
        assert!(!state.cdp.iter().any(|cmd| cmd == "Input.insertText"));
        assert!(state.cdp.iter().any(|cmd| cmd == "Input.dispatchKeyEvent"));
        server.abort();
    }

    #[tokio::test]
    async fn reply_read_failures_recover_without_resending() {
        for failures in [2, 4] {
            let (port, state, server) = spawn_mock().await;
            {
                let mut state = state.lock().await;
                state.verified = true;
                state.post_send_read_errors = failures;
            }
            let browser = ChatGptBrowser::with_test_session(test_session(port).await);
            let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
            let observer = captured.clone();
            browser
                .set_stage_reporter(move |id, stage| {
                    observer.lock().unwrap().push((id.to_owned(), stage))
                })
                .unwrap();
            browser.open("agent-retry").await.unwrap();
            let reply = timeout(
                Duration::from_secs(12),
                browser.send("agent-retry", "Fixture prompt"),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(reply.content, "Fixture answer");
            let health = browser
                .diagnostics(Some("agent-retry"))
                .await
                .reply_poll
                .unwrap();
            assert!(health.retries >= 2);
            assert!(health.last_read_ms.is_some());
            let state = state.lock().await;
            assert_eq!(state.post_send_reads_failed, failures);
            assert_eq!(state.send_releases, 1, "one send release");
            let stages = captured.lock().unwrap().clone();
            assert!(
                stages
                    .iter()
                    .any(|(id, stage)| id == "agent-retry" && *stage == "reply_read_timeout")
            );
            if failures == 4 {
                assert!(
                    stages
                        .iter()
                        .any(|(_, stage)| *stage == "reply_observation_restarted")
                );
            }
            drop(stages);
            drop(state);
            browser.shutdown().await;
            server.abort();
        }
    }

    #[tokio::test]
    async fn worker_tab_opens_on_the_designated_project() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.verified = true;
            mock.chat_url = "https://chatgpt.com/g/g-p-abc123/project".into();
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser
            .set_project_url(Some("https://chatgpt.com/g/g-p-abc123/project/"))
            .expect("valid project");
        browser.open("agent-project").await.expect("open");
        assert_eq!(
            state.lock().await.url,
            "https://chatgpt.com/g/g-p-abc123/project"
        );
        let reply = timeout(
            Duration::from_secs(8),
            browser.send("agent-project", "Fixture prompt"),
        )
        .await
        .expect("send timeout")
        .expect("project send");
        assert_eq!(reply.content, "Fixture answer");
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn automatic_subagent_project_is_created_once_for_concurrent_workers() {
        let (port, state, server) = spawn_mock().await;
        state.lock().await.project_ui_enabled = true;
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.inner.auto_project.store(true, Ordering::Relaxed);
        let (first, second) =
            tokio::join!(browser.open("agent-auto-a"), browser.open("agent-auto-b"));
        first.expect("first tab");
        second.expect("second tab");
        let mock = state.lock().await;
        assert!(mock.project_exists);
        assert_eq!(mock.project_draft, project_setup::NAME);
        assert_eq!(mock.project_creations, 1);
        assert_eq!(mock.project_keyboard_activations, 1);
        assert_eq!(mock.handles.len(), 3, "one tab for each of the two workers");
        assert_eq!(mock.url, "https://chatgpt.com/g/g-p-fixture/project");
        drop(mock);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn automatic_subagent_project_reuses_existing_sidebar_project() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.project_ui_enabled = true;
            mock.project_exists = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.inner.auto_project.store(true, Ordering::Relaxed);
        browser
            .open("agent-existing")
            .await
            .expect("existing project");
        let mock = state.lock().await;
        assert_eq!(mock.project_creations, 0);
        assert_eq!(
            mock.handles.len(),
            2,
            "existing project needs only the worker tab"
        );
        assert_eq!(mock.url, "https://chatgpt.com/g/g-p-fixture/project");
        drop(mock);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn automatic_subagent_project_expands_paginated_sidebar() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.project_ui_enabled = true;
            mock.project_exists = true;
            mock.project_hidden = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.inner.auto_project.store(true, Ordering::Relaxed);
        browser.open("agent-role-row").await.expect("project row");
        let mock = state.lock().await;
        assert_eq!(mock.project_creations, 0, "must not duplicate the project");
        assert_eq!(mock.project_expansions, 1);
        assert_eq!(mock.handles.len(), 2);
        assert_eq!(mock.url, "https://chatgpt.com/g/g-p-fixture/project");
        drop(mock);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn automatic_project_rejects_duplicate_names_without_creating() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.project_ui_enabled = true;
            mock.project_exists = true;
            mock.project_ambiguous = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.inner.auto_project.store(true, Ordering::Relaxed);
        assert!(matches!(
            browser.open("agent-duplicate").await,
            Err(BrowserError::ProjectAmbiguous)
        ));
        assert_eq!(state.lock().await.project_creations, 0);
        assert_eq!(
            browser
                .diagnostics(Some("agent-duplicate"))
                .await
                .page_count,
            0
        );
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn cached_project_opens_directly_in_one_worker_tab_after_restart() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.project_ui_enabled = true;
            mock.project_exists = true;
        }
        let profile = tempfile::tempdir().expect("test profile");
        let project = "https://chatgpt.com/g/g-p-fixture/project";
        tokio::fs::write(
            profile.path().join("novagpt-subagent-project.json"),
            json!({"version": 1, "name": project_setup::NAME, "url": project}).to_string(),
        )
        .await
        .expect("cache fixture");
        let mut browser = ChatGptBrowser::with_test_session(test_session(port).await);
        Arc::get_mut(&mut browser.inner)
            .expect("exclusive test browser")
            .config
            .profile = profile.path().to_path_buf();
        browser.inner.auto_project.store(true, Ordering::Relaxed);
        browser.open("agent-cached").await.expect("cached project");
        let mock = state.lock().await;
        assert_eq!(mock.project_creations, 0);
        assert_eq!(mock.handles.len(), 2, "only the worker tab is created");
        assert_eq!(
            mock.project_navigations, 1,
            "open directly at the cached URL"
        );
        assert_eq!(mock.url, project);
        drop(mock);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn automatic_project_setup_fails_closed_when_controls_are_missing() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.project_ui_enabled = true;
            mock.project_ui_missing = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.inner.auto_project.store(true, Ordering::Relaxed);
        assert!(matches!(
            browser.open("agent-no-ui").await,
            Err(BrowserError::ProjectSetup)
        ));
        assert_eq!(state.lock().await.project_creations, 0);
        assert_eq!(browser.diagnostics(Some("agent-no-ui")).await.page_count, 0);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn automatic_project_pauses_for_manual_verification_then_recovers() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.project_ui_enabled = true;
            mock.project_verification = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.inner.auto_project.store(true, Ordering::Relaxed);
        assert!(matches!(
            browser.open("agent-manual").await,
            Err(BrowserError::Manual("verification"))
        ));
        assert_eq!(state.lock().await.project_creations, 0);
        state.lock().await.project_verification = false;
        browser
            .open("agent-manual")
            .await
            .expect("retry after human verification");
        let mock = state.lock().await;
        assert_eq!(mock.project_creations, 1);
        assert_eq!(
            mock.handles.len(),
            2,
            "resume reuses the original worker tab"
        );
        drop(mock);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn leaving_the_project_blocks_before_any_input() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.verified = true;
            mock.chat_url = "https://chatgpt.com/".into();
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser
            .set_project_url(Some("https://chatgpt.com/g/g-p-abc123/project"))
            .expect("valid project");
        browser.open("agent-outside").await.expect("open");
        let outcome = timeout(
            Duration::from_secs(8),
            browser.send("agent-outside", "Fixture prompt"),
        )
        .await
        .expect("send timeout");
        assert!(matches!(outcome, Err(BrowserError::ProjectMismatch)));
        let mock = state.lock().await;
        assert_eq!(mock.clicks, 0, "nothing was submitted");
        assert_eq!(mock.inserted, 0, "nothing was typed");
        assert_eq!(mock.keys, 0, "no keystroke was dispatched");
        drop(mock);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn reopened_conversation_accepts_a_follow_up_outside_the_project_page() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.verified = true;
            mock.chat_url = "https://chatgpt.com/c/68f0-abc".into();
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser
            .set_project_url(Some("https://chatgpt.com/g/g-p-abc123/project"))
            .expect("valid project");
        browser
            .open_at("agent-reopen", "https://chatgpt.com/c/68f0-abc/")
            .await
            .expect("reopen");
        assert_eq!(state.lock().await.url, "https://chatgpt.com/c/68f0-abc");
        let reply = timeout(
            Duration::from_secs(8),
            browser.send("agent-reopen", "Fixture follow-up"),
        )
        .await
        .expect("send timeout")
        .expect("reopened send");
        assert_eq!(reply.content, "Fixture answer");
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn invalid_project_and_conversation_urls_are_rejected() {
        let (port, _state, server) = spawn_mock().await;
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        for rejected in [
            "https://evil.test/g/g-p-abc/project",
            "http://chatgpt.com/g/g-p-abc/project",
            "https://chatgpt.com/g/g-p-abc/project?next=1",
            "https://chatgpt.com/c/abc",
        ] {
            assert!(
                browser.set_project_url(Some(rejected)).is_err(),
                "accepted project: {rejected}"
            );
        }
        for rejected in [
            "https://evil.test/c/abc",
            "https://chatgpt.com/c/abc?x=1",
            "https://chatgpt.com/g/g-p-abc/project",
        ] {
            assert!(
                browser.open_at("agent-bad", rejected).await.is_err(),
                "accepted conversation: {rejected}"
            );
        }
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn interstitial_waits_for_manual_verification_then_resumes_same_unsent_prompt() {
        let (port, state, server) = spawn_mock().await;
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-verified").await.expect("open");
        let first = timeout(
            Duration::from_secs(3),
            browser.send("agent-verified", "Retained fixture prompt"),
        )
        .await
        .expect("first probe")
        .expect_err("manual verification");
        assert!(matches!(first, BrowserError::Manual("verification")));
        assert_eq!(
            browser
                .diagnostics(Some("agent-verified"))
                .await
                .manual_check,
            Some("verification".to_owned())
        );
        {
            let mut state = state.lock().await;
            state.verified = true;
            state.inserted = 0;
        }
        let reply = timeout(
            Duration::from_secs(8),
            browser.send("agent-verified", "Retained fixture prompt"),
        )
        .await
        .expect("resume")
        .expect("reply");
        assert_eq!(reply.content, "Fixture answer");
        assert_eq!(
            state.lock().await.inserted_text,
            "Retained fixture prompt",
            "the prompt is typed exactly once after verification"
        );
        assert!(
            browser
                .diagnostics(Some("agent-verified"))
                .await
                .manual_check
                .is_none()
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_stale_submitted_tab_cannot_silently_replay_a_prompt() {
        let (port, state, server) = spawn_mock().await;
        let session = test_session(port).await;
        let tab = session.first_tab().await.expect("tab");
        let browser = ChatGptBrowser::with_test_session(session.clone());
        browser.inner.pages.lock().await.insert(
            "agent-crashed".into(),
            Arc::new(Page {
                transport: tab,
                background: None,
                pacing: InteractionPacing::instant(),
                cancelled: AtomicBool::new(false),
                submission_attempted: AtomicBool::new(true),
                ever_submitted: AtomicBool::new(true),
                verification_seen: AtomicBool::new(false),
                project_confirmed: AtomicBool::new(false),
                send_lock: Mutex::new(()),
                pending_before: Mutex::new(Some(PendingReply {
                    before: 0,
                    started: Instant::now(),
                })),
                reply_health: Mutex::new(None),
                manual: Mutex::new(None),
                recent_events: Mutex::new(VecDeque::new()),
                previous_state: Mutex::new(None),
                console: Mutex::new(VecDeque::new()),
                console_seen: Mutex::new(VecDeque::new()),
                reporter: None,
                audit: None,
            }),
        );
        session.close().await.expect("close session");
        assert!(matches!(
            browser.send("agent-crashed", "Never replay").await,
            Err(BrowserError::AmbiguousSubmission)
        ));
        let diagnostic = browser.diagnostics(Some("agent-crashed")).await;
        assert!(
            diagnostic
                .recent_events
                .iter()
                .any(|event| event == "recovery_blocked_after_send")
        );
        assert_eq!(diagnostic.page_count, 1);
        assert_eq!(state.lock().await.inserted, 0);
        server.abort();
    }

    #[tokio::test]
    async fn foreground_gate_blocks_input_but_not_page_observation() {
        let (port, state, server) = spawn_mock().await;
        state.lock().await.verified = true;
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-queued").await.expect("open");
        let gate = browser.inner.foreground_lock.lock().await;
        let worker = browser.clone();
        let send = tokio::spawn(async move { worker.send("agent-queued", "Queued prompt").await });
        timeout(Duration::from_secs(3), async {
            loop {
                if browser
                    .diagnostics(Some("agent-queued"))
                    .await
                    .recent_events
                    .iter()
                    .any(|e| e == "composer_ready")
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("page observation progresses while input is queued");
        assert_eq!(state.lock().await.keys, 0);
        assert_eq!(state.lock().await.inserted, 0);
        drop(gate);
        let reply = timeout(Duration::from_secs(8), send)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reply.content, "Fixture answer");
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn send_aborts_without_input_when_the_tab_cannot_be_focused() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut state = state.lock().await;
            state.verified = true;
            state.not_focused = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-hidden").await.expect("open");
        let result = timeout(
            Duration::from_secs(4),
            browser.send("agent-hidden", "Must not be typed"),
        )
        .await
        .expect("no hang")
        .expect_err("unfocused tab");
        assert!(matches!(result, BrowserError::Manual("focus")));
        let diagnostics = browser.diagnostics(Some("agent-hidden")).await;
        assert!(diagnostics.page_ready);
        assert_eq!(diagnostics.manual_check.as_deref(), Some("focus"));
        let guard = state.lock().await;
        assert_eq!(guard.keys, 0, "no keystroke may be dispatched");
        assert_eq!(guard.inserted, 0, "no text insertion may be dispatched");
        assert!(!guard.pressed, "no submit click may be dispatched");
        assert!(!guard.cdp.iter().any(|cmd| cmd == "Input.insertText"));
        assert!(!guard.cdp.iter().any(|cmd| cmd == "Input.dispatchKeyEvent"));
        let handles = guard.handles.clone();
        drop(guard);
        state.lock().await.not_focused = false;
        let reply = timeout(
            Duration::from_secs(8),
            browser.send("agent-hidden", "Must not be typed"),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reply.content, "Fixture answer");
        assert_eq!(state.lock().await.handles, handles);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn submission_acknowledgement_does_not_wait_for_reply() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut guard = state.lock().await;
            guard.verified = true;
            guard.hold_reply = true;
            guard.ack_via_generation_only = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-ack").await.unwrap();
        let (signal, ack) = oneshot::channel();
        let worker = browser.clone();
        let reply = tokio::spawn(async move {
            worker
                .send_with_submission("agent-ack", "Fixture prompt", signal)
                .await
        });
        timeout(Duration::from_secs(3), ack).await.unwrap().unwrap();
        assert!(state.lock().await.released);
        assert!(!reply.is_finished());
        assert!(
            browser
                .diagnostics(Some("agent-ack"))
                .await
                .recent_events
                .iter()
                .any(|event| event == "submission_observed")
        );
        state.lock().await.reply_ready = true;
        assert_eq!(
            timeout(Duration::from_secs(5), reply)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .content,
            "Fixture answer"
        );
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn transient_focus_loss_after_composition_recovers_without_another_activation() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut guard = state.lock().await;
            guard.verified = true;
            guard.focus_loss_after_input = 1;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-transient").await.unwrap();
        let reply = timeout(
            Duration::from_secs(5),
            browser.send("agent-transient", "Fixture prompt"),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reply.content, "Fixture answer");
        let events = browser
            .diagnostics(Some("agent-transient"))
            .await
            .recent_events;
        assert!(
            events
                .iter()
                .any(|event| event == "composition_focus_restored")
        );
        assert_eq!(
            state
                .lock()
                .await
                .cdp
                .iter()
                .filter(|event| *event == "Page.bringToFront")
                .count(),
            1
        );
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn newlines_are_typed_as_shift_enter_without_early_submission() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut state = state.lock().await;
            state.verified = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-newline").await.expect("open");
        let reply = timeout(
            Duration::from_secs(8),
            browser.send("agent-newline", "first\nsecond"),
        )
        .await
        .expect("send timeout")
        .expect("reply");
        assert_eq!(reply.content, "Fixture answer");
        let state = state.lock().await;
        assert_eq!(state.shift_enters, 1);
        assert_eq!(state.inserted, 0);
        assert_eq!(state.inserted_text, "first\nsecond");
        assert!(state.released, "the only submission is the send click");
        server.abort();
    }

    #[tokio::test]
    async fn an_obscured_send_button_is_not_clicked_blindly() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut state = state.lock().await;
            state.verified = true;
            state.obscured = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.open("agent-covered").await.expect("open");
        let result = timeout(
            Duration::from_secs(8),
            browser.send("agent-covered", "Do not click an overlay"),
        )
        .await
        .expect("no hang")
        .expect_err("obscured button");
        assert!(matches!(result, BrowserError::InteractionBlocked));
        let diagnostics = browser.diagnostics(Some("agent-covered")).await;
        assert!(
            diagnostics
                .recent_events
                .iter()
                .any(|event| event == "send_button_obscured")
        );
        let state = state.lock().await;
        assert!(!state.pressed, "a covered button must not be clicked");
        assert_eq!(state.inserted, 0);
        server.abort();
    }

    #[tokio::test]
    async fn completed_turn_cannot_recreate_a_lost_conversation() {
        let (port, state, server) = spawn_mock().await;
        let session = test_session(port).await;
        let tab = session.first_tab().await.expect("tab");
        let browser = ChatGptBrowser::with_test_session(session.clone());
        browser.inner.pages.lock().await.insert(
            "agent-used-tab".into(),
            Arc::new(Page {
                transport: tab,
                background: None,
                pacing: InteractionPacing::instant(),
                cancelled: AtomicBool::new(false),
                submission_attempted: AtomicBool::new(false),
                ever_submitted: AtomicBool::new(true),
                verification_seen: AtomicBool::new(false),
                project_confirmed: AtomicBool::new(false),
                send_lock: Mutex::new(()),
                pending_before: Mutex::new(None),
                reply_health: Mutex::new(None),
                manual: Mutex::new(None),
                recent_events: Mutex::new(VecDeque::new()),
                previous_state: Mutex::new(None),
                console: Mutex::new(VecDeque::new()),
                console_seen: Mutex::new(VecDeque::new()),
                reporter: None,
                audit: None,
            }),
        );
        session.close().await.expect("expired driver target");
        assert!(matches!(
            browser
                .send("agent-used-tab", "Do not send to a new tab")
                .await,
            Err(BrowserError::AmbiguousSubmission)
        ));
        assert_eq!(state.lock().await.inserted, 0);
        assert_eq!(state.lock().await.handles.len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn a_seen_verification_suppresses_automatic_recovery() {
        let (port, _state, server) = spawn_mock().await;
        let session = test_session(port).await;
        let tab = session.first_tab().await.expect("tab");
        let browser = ChatGptBrowser::with_test_session(session.clone());
        browser.inner.pages.lock().await.insert(
            "agent-verify".into(),
            Arc::new(Page {
                transport: tab,
                background: None,
                pacing: InteractionPacing::instant(),
                cancelled: AtomicBool::new(false),
                submission_attempted: AtomicBool::new(false),
                ever_submitted: AtomicBool::new(false),
                verification_seen: AtomicBool::new(true),
                project_confirmed: AtomicBool::new(false),
                send_lock: Mutex::new(()),
                pending_before: Mutex::new(None),
                reply_health: Mutex::new(None),
                manual: Mutex::new(None),
                recent_events: Mutex::new(VecDeque::new()),
                previous_state: Mutex::new(None),
                console: Mutex::new(VecDeque::new()),
                console_seen: Mutex::new(VecDeque::new()),
                reporter: None,
                audit: None,
            }),
        );
        session.close().await.expect("close session");
        let outcome = browser
            .send("agent-verify", "Never retry through a challenge")
            .await;
        assert!(
            matches!(outcome, Err(BrowserError::Manual("verification"))),
            "{outcome:?}"
        );
        let diagnostics = browser.diagnostics(Some("agent-verify")).await;
        assert!(
            diagnostics
                .recent_events
                .iter()
                .any(|event| event == "recovery_blocked_by_verification")
        );
        assert_eq!(diagnostics.manual_check.as_deref(), Some("verification"));
        server.abort();
    }

    #[tokio::test]
    async fn browsing_does_not_require_subagent_project_setup() {
        let (port, state, server) = spawn_mock().await;
        {
            let mut mock = state.lock().await;
            mock.project_ui_enabled = true;
            mock.project_ui_missing = true;
        }
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.inner.auto_project.store(true, Ordering::Relaxed);
        browser.browse_open().await.expect("browse without project");
        let mock = state.lock().await;
        assert_eq!(mock.project_creations, 0);
        assert_eq!(mock.url, "about:blank");
        drop(mock);
        browser.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn browsing_tools_use_webdriver_cdp_and_return_viewable_image() {
        let (port, state, server) = spawn_mock().await;
        state.lock().await.logs = vec![json!({
            "level":"WARNING",
            "message":"https://secret.example/path fixture warning"
        })];
        let browser = ChatGptBrowser::with_test_session(test_session(port).await);
        browser.browse_open().await.expect("browse open");
        let page = browser
            .browse_navigate("http://localhost:5173/")
            .await
            .expect("navigate");
        assert_eq!(page.title, "Ace Blocker");
        assert!(page.text.contains("Configure once."));
        assert!(matches!(
            browser.browse_viewport(100, 600, 1.0).await,
            Err(BrowserError::InvalidControl)
        ));
        assert!(matches!(
            browser.browse_viewport(2560, 1800, 3.0).await,
            Err(BrowserError::InvalidControl)
        ));
        assert!(matches!(
            browser.browse_viewport(800, 600, f64::NAN).await,
            Err(BrowserError::InvalidControl)
        ));
        assert_eq!(
            browser
                .browse_viewport(800, 600, 2.0)
                .await
                .expect("viewport")
                .width,
            800
        );
        let inspection = browser.browse_inspect().await.expect("inspect");
        assert_eq!(inspection.broken_images, 1);
        assert_eq!(inspection.controls[0].selector.as_deref(), Some("#save"));
        assert_eq!(inspection.document_width, 801);
        assert!(browser.browse_click("#save").await.expect("click"));
        assert!(
            browser
                .browse_type("#search", "fixture text")
                .await
                .expect("type")
        );
        let screenshot = browser.browse_screenshot().await.expect("screenshot");
        assert!(screenshot.png_base64.starts_with("iVBORw0KGgo"));
        assert_eq!(screenshot.width, 800);
        assert_eq!(screenshot.url, "http://localhost:5173/");
        let console = browser.browse_console().await.expect("console");
        assert!(
            console
                .entries
                .iter()
                .any(|entry| entry.message.contains("fixture warning"))
        );
        assert!(
            console
                .entries
                .iter()
                .all(|entry| !entry.message.contains("secret.example"))
        );
        browser.browse_close().await.expect("browse close");
        let state = state.lock().await;
        assert_eq!(state.inserted, 1);
        assert!(state.released);
        assert!(state.cdp.iter().any(|cmd| cmd == "Page.captureScreenshot"));
        assert!(
            state
                .cdp
                .iter()
                .any(|cmd| cmd == "Emulation.setDeviceMetricsOverride")
        );
        server.abort();
    }
}
