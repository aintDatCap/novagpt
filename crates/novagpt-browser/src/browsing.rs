//! Explicit user-directed browsing, separate from worker submission policy.
use super::{BROWSE_TAB, BrowserDiagnostics, BrowserError, ChatGptBrowser, HOME};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::time::{Duration, Instant, sleep};

const MAX_BROWSE_TEXT: usize = 20_000;
const MAX_SCREENSHOT_BASE64: usize = 8 * 1024 * 1024;
const MAX_SELECTOR: usize = 512;
const MAX_INPUT_TEXT: usize = 16_000;

#[derive(Clone, Debug, Serialize)]
pub struct BrowsedPage {
    pub url: String,
    pub title: String,
    pub text: String,
}

/// Screenshot data is only returned as an MCP image block, never as a text log.
#[derive(Clone, Debug)]
pub struct BrowserScreenshot {
    pub png_base64: String,
    pub url: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct BrowserControl {
    pub tag: String,
    pub label: String,
    pub selector: Option<String>,
}

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct BrowserInspection {
    pub url: String,
    pub title: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub document_width: u32,
    pub broken_images: usize,
    pub headings: Vec<String>,
    pub controls: Vec<BrowserControl>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BrowserConsoleEntry {
    pub kind: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct BrowserConsole {
    pub url: String,
    pub entries: Vec<BrowserConsoleEntry>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BrowserViewport {
    pub width: u32,
    pub height: u32,
    pub device_scale_factor: f64,
}

impl ChatGptBrowser {
    /// Open a visible, dedicated browsing tab, separate from all subagent tabs.
    /// This operation reuses the same owned Chrome process/profile.
    pub async fn browse_open(&self) -> Result<BrowserDiagnostics, BrowserError> {
        // Validate the owned Chrome process before reusing a remembered tab.
        let _ = self.chrome().await?;
        if self.page(BROWSE_TAB).await.is_err() {
            // Browsing must remain available if subagent project setup fails.
            // Only worker tabs should enter the automatic project flow.
            match self.open_url(BROWSE_TAB, HOME, true).await {
                Ok(()) | Err(BrowserError::Unavailable) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(self.diagnostics(Some(BROWSE_TAB)).await)
    }

    /// Explicit user request to show the Chrome owned by subagents. Reuse an
    /// existing agent tab without navigating it or interrupting its worker.
    /// When no agent tab exists, open a separate blank browsing tab instead.
    pub async fn show_subagent_chrome(&self) -> Result<(), BrowserError> {
        let agent_page = {
            let pages = self.inner.pages.lock().await;
            pages
                .iter()
                .filter(|(id, page)| id.as_str() != BROWSE_TAB && !page.transport.is_closed())
                .min_by(|left, right| left.0.cmp(right.0))
                .map(|(_, page)| Arc::clone(page))
        };
        let page = match agent_page {
            Some(page) => page,
            None => {
                self.browse_open().await?;
                self.page(BROWSE_TAB).await?
            }
        };
        let _foreground_guard = self.inner.foreground_lock.lock().await;
        page.ensure_interactive().await
    }

    /// Navigate the dedicated browsing tab. No arbitrary JavaScript is accepted
    /// through MCP. Subagent pages and their conversations are unaffected.
    pub async fn browse_navigate(&self, url: &str) -> Result<BrowsedPage, BrowserError> {
        let target = self.approved_url(url)?;
        let _foreground_guard = self.inner.foreground_lock.lock().await;
        let page = self.page(BROWSE_TAB).await?;
        let previous = page
            .eval("location.href")
            .await?
            .as_str()
            .unwrap_or("")
            .to_owned();
        // Diagnostics from a previous browsing destination must not be
        // mistaken for errors produced by the next website.
        page.console.lock().await.clear();
        page.console_seen.lock().await.clear();
        page.transport
            .goto(target.as_str())
            .await
            .map_err(BrowserError::from)?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let state = page
                .eval("({url:location.href,ready:document.readyState})")
                .await;
            match state {
                Ok(state) => {
                    if let Some(current) = state["url"].as_str()
                        && (current != previous || current == target.as_str())
                        && state["ready"] != "loading"
                    {
                        self.approved_url(current)?;
                        return self.browse_read().await;
                    }
                }
                Err(BrowserError::Protocol) => {} // transient navigation context change
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(BrowserError::Timeout);
            }
            sleep(Duration::from_millis(250)).await;
        }
    }

    /// Read only visible DOM text, title and URL from the dedicated tab.
    /// The current URL is rechecked after navigation/redirects.
    pub async fn browse_read(&self) -> Result<BrowsedPage, BrowserError> {
        let page = self.page(BROWSE_TAB).await?;
        let value = page
            .eval("(() => ({url:location.href,title:document.title,text:(document.body?.innerText || '').slice(0,20000)}))()")
            .await?;
        let url = value["url"].as_str().ok_or(BrowserError::Protocol)?;
        self.approved_url(url)?;
        let title = value["title"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(300)
            .collect();
        let text = value["text"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(MAX_BROWSE_TEXT)
            .collect();
        Ok(BrowsedPage {
            url: url.to_owned(),
            title,
            text,
        })
    }

    /// Inspect a bounded set of visible elements and common layout problems.
    /// This returns page data, not executable JavaScript or hidden DOM.
    pub async fn browse_inspect(&self) -> Result<BrowserInspection, BrowserError> {
        let page = self.page(BROWSE_TAB).await?;
        let value = page.eval(r#"(() => {
            const visible = el => {
                const r = el.getBoundingClientRect();
                const s = getComputedStyle(el);
                return r.width > 0 && r.height > 0 &&
                    s.display !== 'none' && s.visibility !== 'hidden';
            };
            const short = s => String(s || '').trim().slice(0, 160);
            const controls = [...document.querySelectorAll('button, a, input, textarea, select, [role="button"]')]
                .filter(visible).slice(0, 60).map(el => {
                    const testid = el.getAttribute('data-testid');
                    const selector = el.id ? '#' + CSS.escape(el.id) :
                        testid ? '[data-testid=' + JSON.stringify(testid) + ']' : null;
                    return {
                        tag: el.tagName.toLowerCase(),
                        label: short(el.getAttribute('aria-label') || el.innerText ||
                            el.getAttribute('placeholder') || el.getAttribute('type')),
                        selector
                    };
                });
            return {
                url: location.href,
                title: short(document.title),
                viewport_width: innerWidth,
                viewport_height: innerHeight,
                document_width: document.documentElement.scrollWidth,
                broken_images: [...document.images].filter(img => !img.complete || img.naturalWidth === 0).length,
                headings: [...document.querySelectorAll('h1,h2,h3')]
                    .filter(visible).slice(0, 40).map(el => short(el.innerText)),
                controls
            };
        })()"#).await?;
        let url = value["url"].as_str().ok_or(BrowserError::Protocol)?;
        self.approved_url(url)?;
        serde_json::from_value(value).map_err(|_| BrowserError::Protocol)
    }

    /// Capture the visible viewport only (not a full-page or private offscreen dump).
    /// The MCP adapter renders the returned PNG as an actual image content block.
    pub async fn browse_screenshot(&self) -> Result<BrowserScreenshot, BrowserError> {
        let page = self.page(BROWSE_TAB).await?;
        let before = page
            .eval("({url:location.href,width:innerWidth,height:innerHeight})")
            .await?;
        let url = before["url"].as_str().ok_or(BrowserError::Protocol)?;
        self.approved_url(url)?;
        page.command("Page.enable", json!({})).await?;
        let screenshot = page
            .command(
                "Page.captureScreenshot",
                json!({"format":"png","captureBeyondViewport":false,"fromSurface":true}),
            )
            .await?;
        let data = screenshot["data"].as_str().ok_or(BrowserError::Protocol)?;
        if data.len() > MAX_SCREENSHOT_BASE64 {
            return Err(BrowserError::TooLarge);
        }
        // A page can navigate during capture: never return content from an
        // unapproved redirect, even when the original page was approved.
        let after = page.eval("location.href").await?;
        let final_url = after.as_str().ok_or(BrowserError::Protocol)?;
        self.approved_url(final_url)?;
        if url != final_url {
            return Err(BrowserError::Unavailable);
        }
        Ok(BrowserScreenshot {
            png_base64: data.to_owned(),
            url: url.to_owned(),
            width: before["width"].as_u64().unwrap_or(0).min(u32::MAX as u64) as u32,
            height: before["height"].as_u64().unwrap_or(0).min(u32::MAX as u64) as u32,
        })
    }

    /// Emulate a desktop viewport to test responsive layouts. Dimensions and
    /// scale are bounded to avoid excessive image/memory allocations.
    pub async fn browse_viewport(
        &self,
        width: u32,
        height: u32,
        device_scale_factor: f64,
    ) -> Result<BrowserViewport, BrowserError> {
        if !(320..=2560).contains(&width)
            || !(240..=1800).contains(&height)
            || !device_scale_factor.is_finite()
            || !(1.0..=3.0).contains(&device_scale_factor)
            || width as f64 * height as f64 * device_scale_factor.powi(2) > 10_000_000.0
        {
            return Err(BrowserError::InvalidControl);
        }
        let page = self.page(BROWSE_TAB).await?;
        let location = page.eval("location.href").await?;
        self.approved_url(location.as_str().ok_or(BrowserError::Protocol)?)?;
        page.command(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width":width, "height":height,
                "deviceScaleFactor":device_scale_factor, "mobile":false
            }),
        )
        .await?;
        Ok(BrowserViewport {
            width,
            height,
            device_scale_factor,
        })
    }

    /// Click a visible, unobscured element using a physical browser mouse event.
    pub async fn browse_click(&self, selector: &str) -> Result<bool, BrowserError> {
        validate_selector(selector)?;
        let _foreground_guard = self.inner.foreground_lock.lock().await;
        let page = self.page(BROWSE_TAB).await?;
        let location = page.eval("location.href").await?;
        self.approved_url(location.as_str().ok_or(BrowserError::Protocol)?)?;
        let expression = format!(
            r#"(() => {{
            let el;
            try {{ el = document.querySelector({selector}); }} catch {{ return null; }}
            if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return null;
            const r = el.getBoundingClientRect(), s = getComputedStyle(el);
            if (r.width <= 0 || r.height <= 0 || s.display === 'none' ||
                s.visibility === 'hidden') return null;
            const x = Math.max(0, Math.min(innerWidth - 1, r.left + r.width / 2));
            const y = Math.max(0, Math.min(innerHeight - 1, r.top + r.height / 2));
            if (x < r.left || x > r.right || y < r.top || y > r.bottom) return null;
            const hit = document.elementFromPoint(x, y);
            if (!hit || !(el === hit || el.contains(hit))) return null;
            return {{x,y,href: el.closest('a[href]')?.href || null}};
        }})()"#,
            selector = json!(selector)
        );
        let point = page.eval(&expression).await?;
        if let Some(href) = point["href"].as_str() {
            self.approved_url(href)?;
        }
        let (Some(x), Some(y)) = (point["x"].as_f64(), point["y"].as_f64()) else {
            return Err(BrowserError::InvalidControl);
        };
        page.transport
            .click_at(x, y)
            .await
            .map_err(BrowserError::from)?;
        Ok(true)
    }

    /// Type into a visible editable web form field; never fill passwords or
    /// file inputs. Authentication and verification remain entirely manual.
    pub async fn browse_type(&self, selector: &str, text: &str) -> Result<bool, BrowserError> {
        validate_selector(selector)?;
        if text.is_empty() || text.len() > MAX_INPUT_TEXT {
            return Err(BrowserError::InvalidControl);
        }
        let _foreground_guard = self.inner.foreground_lock.lock().await;
        let page = self.page(BROWSE_TAB).await?;
        let location = page.eval("location.href").await?;
        self.approved_url(location.as_str().ok_or(BrowserError::Protocol)?)?;
        let expression = format!(
            r#"(() => {{
            let el;
            try {{ el = document.querySelector({selector}); }} catch {{ return false; }}
            if (!el || el.disabled || el.readOnly || el.getAttribute('aria-disabled') === 'true') return false;
            const r = el.getBoundingClientRect(), s = getComputedStyle(el);
            if (r.width <= 0 || r.height <= 0 || s.display === 'none' || s.visibility === 'hidden')
                return false;
            const tag = el.tagName.toLowerCase();
            if (tag === 'input' && !['text','search','email','url','tel','number'].includes(el.type))
                return false;
            if (tag !== 'input' && tag !== 'textarea' && !el.isContentEditable) return false;
            el.focus();
            if (tag === 'input' || tag === 'textarea') el.select();
            else {{
                const selection = getSelection(), range = document.createRange();
                range.selectNodeContents(el);
                selection.removeAllRanges();
                selection.addRange(range);
            }}
            return document.activeElement === el;
        }})()"#,
            selector = json!(selector)
        );
        if page.eval(&expression).await? != Value::Bool(true) {
            return Err(BrowserError::InvalidControl);
        }
        page.transport
            .insert_text(text)
            .await
            .map_err(BrowserError::from)?;
        Ok(true)
    }

    /// Read recent console messages, JavaScript exceptions and HTTP/network
    /// failures captured from the browsing tab. Stored only in process memory.
    pub async fn browse_console(&self) -> Result<BrowserConsole, BrowserError> {
        let page = self.page(BROWSE_TAB).await?;
        // Refresh ChromeDriver's browser log after validating the origin;
        // entries are redacted and bounded before they leave the process.
        let location = page.eval("location.href").await?;
        let url = location.as_str().ok_or(BrowserError::Protocol)?;
        self.approved_url(url)?;
        page.refresh_console().await;
        let entries = page.console.lock().await.iter().cloned().collect();
        Ok(BrowserConsole {
            url: url.to_owned(),
            entries,
        })
    }

    pub async fn browse_close(&self) -> Result<(), BrowserError> {
        self.close(BROWSE_TAB).await
    }
}

pub(super) fn validate_selector(selector: &str) -> Result<(), BrowserError> {
    if selector.trim().is_empty()
        || selector.len() > MAX_SELECTOR
        || selector.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(BrowserError::InvalidControl);
    }
    Ok(())
}
