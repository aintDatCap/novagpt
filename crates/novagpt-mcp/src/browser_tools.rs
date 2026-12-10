//! MCP adapters for browsing and the read-only browser bridge.
use crate::{
    NovaMcp,
    reply::{external_reply, tool_reply},
};
use base64::Engine;
use novagpt_core::NovaError;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_router,
};
use serde::Deserialize;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BrowserReadArgs {
    /// Explicit CDP target ID from browser_tabs, not a URL or free-form JavaScript.
    tab_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BrowserNavigateArgs {
    /// Public HTTPS website address; no internal hosts or embedded credentials.
    url: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BrowserViewportArgs {
    /// Viewport width in CSS pixels (320–2560).
    width: u32,
    /// Viewport height in CSS pixels (240–1800).
    height: u32,
    /// Device pixel ratio (1–3, defaults to 1).
    #[serde(default)]
    device_scale_factor: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BrowserElementArgs {
    /// CSS selector for a visible element on the dedicated browsing tab.
    selector: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BrowserTypeArgs {
    /// CSS selector for a visible, non-password editable field.
    selector: String,
    /// Text to insert into the selected field (replaces its current content).
    text: String,
}

#[tool_router(router = browser_tool_router, vis = "pub(super)")]
impl NovaMcp {
    #[tool(
        description = "List only manually open Chrome tabs at the explicit approved HTTPS origin; bridge must be opt-in at startup"
    )]
    async fn browser_tabs(&self) -> CallToolResult {
        let reply = match &self.extras.browser_bridge {
            Some(bridge) => external_reply(bridge.tabs().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Browser Bridge disabled; enable it explicitly at startup".into(),
            ))),
        };
        self.observed("browser_tabs", reply)
    }

    #[tool(
        description = "Read visible text of a selected approved Chrome tab without navigation or browser input"
    )]
    async fn browser_tab_read(
        &self,
        Parameters(args): Parameters<BrowserReadArgs>,
    ) -> CallToolResult {
        let reply = match &self.extras.browser_bridge {
            Some(bridge) => external_reply(bridge.read_tab(&args.tab_id).await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Browser Bridge disabled; enable it explicitly at startup".into(),
            ))),
        };
        self.observed("browser_tab_read", reply)
    }

    #[tool(
        description = "Launch a visible NovaGPT-owned Chrome window and open its dedicated browsing tab, separate from subagent tabs. Requires ChatGPT Browser enabled at startup."
    )]
    async fn browser_open(&self) -> CallToolResult {
        let result = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_open().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_open", result)
    }

    #[tool(
        description = "Navigate the dedicated browser tab to public HTTPS or an explicitly specified HTTP(S) loopback URL (localhost, 127.0.0.1, [::1], any port). Call browser_open first; LAN and internal hosts are denied."
    )]
    async fn browser_navigate(
        &self,
        Parameters(args): Parameters<BrowserNavigateArgs>,
    ) -> CallToolResult {
        let result = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_navigate(&args.url).await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_navigate", result)
    }

    #[tool(
        description = "Read bounded visible page text, title and approved URL (public HTTPS or loopback) from the dedicated Chrome browsing tab. No cookies, passwords, hidden DOM, or arbitrary JavaScript."
    )]
    async fn browser_read(&self) -> CallToolResult {
        let result = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_read().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_read", result)
    }

    #[tool(
        description = "Capture a real PNG of the dedicated browser tab's visible viewport. Requires an approved public HTTPS or loopback URL and enforces image size limits."
    )]
    async fn browser_screenshot(&self) -> CallToolResult {
        let result = match &self.extras.browser {
            Some(browser) => browser.browse_screenshot().await,
            None => {
                return self.observed(
                    "browser_screenshot",
                    tool_reply::<()>(Err(NovaError::InvalidInput(
                        "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
                    ))),
                );
            }
        };
        let reply = match result {
            Ok(screenshot) => {
                let decoded =
                    base64::engine::general_purpose::STANDARD.decode(&screenshot.png_base64);
                match decoded {
                    Ok(bytes)
                        if bytes.len() <= 6 * 1024 * 1024
                            && bytes.starts_with(b"\x89PNG\r\n\x1a\n") =>
                    {
                        let mut response = CallToolResult::success(vec![ContentBlock::image(
                            screenshot.png_base64,
                            "image/png",
                        )]);
                        response.structured_content = Some(serde_json::json!({
                            "url": screenshot.url,
                            "width": screenshot.width,
                            "height": screenshot.height,
                            "mime_type": "image/png",
                            "bytes": bytes.len()
                        }));
                        response
                    }
                    _ => tool_reply::<()>(Err(NovaError::InvalidInput(
                        "Browser screenshot was invalid or too large".into(),
                    ))),
                }
            }
            Err(error) => external_reply::<(), _>(Err(error)),
        };
        self.observed("browser_screenshot", reply)
    }

    #[tool(
        description = "Inspect visible headings, interactive elements, selectors, broken images and horizontal overflow for web development; no arbitrary JavaScript or hidden DOM."
    )]
    async fn browser_inspect(&self) -> CallToolResult {
        let reply = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_inspect().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_inspect", reply)
    }

    #[tool(
        description = "Set a bounded responsive desktop viewport on the dedicated browser tab (width 320–2560, height 240–1800, device_scale_factor 1–3)."
    )]
    async fn browser_viewport(
        &self,
        Parameters(args): Parameters<BrowserViewportArgs>,
    ) -> CallToolResult {
        let reply = match &self.extras.browser {
            Some(browser) => external_reply(
                browser
                    .browse_viewport(
                        args.width,
                        args.height,
                        args.device_scale_factor.unwrap_or(1.0),
                    )
                    .await,
            ),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_viewport", reply)
    }

    #[tool(
        description = "Click a visible, unobscured element using a CSS selector and Chrome mouse events. Use only on sites/actions authorized by the user; may submit forms."
    )]
    async fn browser_click(
        &self,
        Parameters(args): Parameters<BrowserElementArgs>,
    ) -> CallToolResult {
        let reply = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_click(&args.selector).await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_click", reply)
    }

    #[tool(
        description = "Replace text in a visible editable CSS-selected field with Chrome input events; password and file fields are forbidden. Authentication stays manual."
    )]
    async fn browser_type(&self, Parameters(args): Parameters<BrowserTypeArgs>) -> CallToolResult {
        let reply = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_type(&args.selector, &args.text).await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_type", reply)
    }

    #[tool(
        description = "Read bounded in-memory JavaScript console messages, exceptions, HTTP error statuses and failed network requests from the dedicated browsing tab. No cookies or request bodies."
    )]
    async fn browser_console(&self) -> CallToolResult {
        let reply = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_console().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_console", reply)
    }

    #[tool(
        description = "Close only NovaGPT's dedicated browsing tab. Does not close the Chrome process or subagent tabs."
    )]
    async fn browser_close(&self) -> CallToolResult {
        let result = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_close().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_close", result)
    }
}
