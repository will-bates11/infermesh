//! The operator console: a chat client over the mesh, plus mesh health and
//! the node's own configuration.
//!
//! The page is static and has no external dependencies; it talks only to this
//! node's own API. It is served unauthenticated because it holds no secrets of
//! its own, while the `/v1/*` data it fetches stays behind the optional
//! API-key auth. The page prompts for the key and keeps it for the session
//! when a request comes back 401.
//!
//! ## Why the assets are separate files
//!
//! The chat view renders model output, and that output came from a peer. A
//! peer is only semi-trusted here, which is the whole reason `trust.toml`
//! exists, so a rendering bug must not be able to reach the admin API that
//! shares this origin. The stylesheet and script are therefore served from
//! their own routes rather than inlined, which lets the page carry a
//! `script-src 'self'` policy with no `unsafe-inline`. Script injected through
//! model output then cannot execute even if the renderer's escaping fails.
//!
//! `include_str!` embeds them at compile time, so the binary stays a single
//! self-contained artifact.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

const INDEX_HTML: &str = include_str!("index.html");
const APP_CSS: &str = include_str!("app.css");
const APP_JS: &str = include_str!("app.js");
const MD_JS: &str = include_str!("md.js");

/// Locks the page to its own origin and to the assets this node serves.
///
/// `script-src 'self'` without `unsafe-inline` is the load-bearing part: it is
/// what stops an injected `<script>` or `onerror=` handler in rendered model
/// output from running. `default-src 'none'` means anything not named here is
/// refused rather than inheriting a permissive default.
const CSP: &str = "default-src 'none'; \
     script-src 'self'; \
     style-src 'self'; \
     connect-src 'self'; \
     img-src 'self' data:; \
     font-src 'self'; \
     base-uri 'none'; \
     form-action 'none'; \
     frame-ancestors 'none'";

fn asset(body: &'static str, content_type: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(CSP),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
        ],
        body,
    )
        .into_response()
}

pub async fn dashboard() -> Response {
    asset(INDEX_HTML, "text/html; charset=utf-8")
}

pub async fn dashboard_css() -> Response {
    asset(APP_CSS, "text/css; charset=utf-8")
}

pub async fn dashboard_js() -> Response {
    asset(APP_JS, "text/javascript; charset=utf-8")
}

/// Markdown rendering for assistant messages. Kept separate from the app so it
/// has no DOM dependency and can be exercised directly under node; see
/// `scripts/test-dashboard-md.js`, which is where its injection cases live.
pub async fn dashboard_md_js() -> Response {
    asset(MD_JS, "text/javascript; charset=utf-8")
}

#[cfg(test)]
mod tests {
    use super::{APP_CSS, APP_JS, CSP, INDEX_HTML, MD_JS};

    /// The page contract spans markup and script, so most checks read them as
    /// one document.
    fn page() -> String {
        format!("{INDEX_HTML}\n{APP_CSS}\n{APP_JS}")
    }

    /// The whole point of splitting the assets out is that the page can refuse
    /// inline script. If inline markup creeps back the policy stops protecting
    /// anything, because injected script would be indistinguishable from the
    /// page's own.
    #[test]
    fn policy_forbids_inline_script_and_the_page_has_none() {
        assert!(CSP.contains("script-src 'self'"));
        assert!(
            !CSP.contains("unsafe-inline") && !CSP.contains("unsafe-eval"),
            "an inline-script escape hatch defeats the policy: {CSP}"
        );
        assert!(
            !INDEX_HTML.contains("<script>"),
            "the page must load script from its own route, never inline it"
        );
        assert!(
            !INDEX_HTML.contains("<style>"),
            "the page must load styles from its own route, never inline them"
        );
        assert!(INDEX_HTML.contains(r#"src="/dashboard/app.js""#));
        assert!(INDEX_HTML.contains(r#"href="/dashboard/app.css""#));
    }

    /// `style-src 'self'` discards every inline style attribute, both in the
    /// served markup and in HTML the script assigns to `innerHTML`. Nothing
    /// errors: the browser logs a violation and the element is unstyled, which
    /// is how the Stop button came to sit beside Send while idle and every
    /// meter rendered empty (#141). Styling is a class in app.css, or a
    /// `data-w` / `data-h` value the script applies through the CSSOM.
    #[test]
    fn nothing_relies_on_an_inline_style_attribute() {
        assert!(CSP.contains("style-src 'self'"));
        for (name, src) in [
            ("index.html", INDEX_HTML),
            ("app.js", APP_JS),
            ("md.js", MD_JS),
        ] {
            for needle in ["style=", "setAttribute('style'", "cssText"] {
                assert!(
                    !src.contains(needle),
                    "{name} contains `{needle}`, which the content security policy blocks"
                );
            }
        }
        // The data-driven sizes have to be applied by script after painting,
        // or they are inert attributes.
        assert!(APP_JS.contains("querySelectorAll('[data-w]')"));
        assert!(APP_JS.contains("querySelectorAll('[data-h]')"));
        // Controls that start hidden do so by class, which the script then
        // toggles. A leftover `.style.display` write would lose to
        // `.hide { display: none !important }`.
        assert!(!APP_JS.contains(".style.display"));
        for id in ["pg-stop", "trust-card", "keys-card"] {
            let tag = INDEX_HTML
                .split('<')
                .find(|t| t.contains(&format!("id=\"{id}\"")))
                .unwrap_or_else(|| panic!("#{id} missing"));
            assert!(tag.contains("hide"), "#{id} must start hidden: <{tag}");
        }
    }

    /// Inline event-handler attributes are inline script by another name and
    /// are equally blocked, so a control wired that way would silently stop
    /// working.
    #[test]
    fn markup_carries_no_inline_event_handlers() {
        for attr in ["onclick=", "onload=", "onerror=", "onsubmit=", "oninput="] {
            assert!(
                !INDEX_HTML.contains(attr),
                "{attr} is inline script and the policy blocks it"
            );
        }
    }

    /// The script finds its controls by id and binds to them as it loads. An id
    /// that the markup dropped or renamed makes that lookup return null, the
    /// bind throws, and everything after it in the file never runs: one
    /// missing chat control would take the Mesh and Settings tabs down with it.
    #[test]
    fn every_id_the_script_looks_up_exists() {
        let page = page();
        let mut checked = 0;
        for call in APP_JS.split("$('").skip(1) {
            let Some(end) = call.find('\'') else {
                continue;
            };
            let id = &call[..end];
            // `$('view-' + name)` builds the id; the prefix is what can be checked.
            let built = call[end + 1..].trim_start().starts_with('+');
            let needle = if built {
                format!("id=\"{id}")
            } else {
                format!("id=\"{id}\"")
            };
            assert!(
                page.contains(&needle),
                "app.js looks up #{id}, which nothing defines"
            );
            checked += 1;
        }
        assert!(
            checked > 40,
            "the scan found only {checked} lookups, so it is not reading the script"
        );
    }

    /// Chat titles, the served-by tag and the timing figures are read back
    /// from browser storage, which another tab, an older build or a person
    /// can have written. They reach the page only through `esc` or a type
    /// check, never as markup.
    #[test]
    fn stored_chat_fields_are_escaped_before_they_are_painted() {
        for needle in [
            "esc(c.title)",
            "esc(m.served)",
            "esc(m.model)",
            "typeof m.served === 'string'",
            "typeof m.ms === 'number'",
            "typeof m.usage.completion_tokens === 'number'",
        ] {
            assert!(
                APP_JS.contains(needle),
                "app.js no longer contains `{needle}`"
            );
        }
    }

    #[test]
    fn assets_load() {
        assert!(APP_CSS.contains(":root"), "stylesheet did not load");
        assert!(APP_JS.contains("function"), "script did not load");
        assert!(MD_JS.contains("function render"), "renderer did not load");
    }

    /// The renderer escapes before it formats, and strips the control
    /// characters its own placeholders are built from. Both are load-bearing,
    /// and `scripts/test-dashboard-md.js` is where the behaviour is actually
    /// exercised; this only catches the module being gutted or swapped out.
    #[test]
    fn renderer_keeps_its_safety_steps() {
        assert!(
            MD_JS.contains("blocks(esc(src), parts)"),
            "input must be escaped before any markdown rule runs"
        );
        assert!(
            MD_JS.contains(r"\u0000-\u0008"),
            "control characters must be stripped so placeholders cannot be forged"
        );
        assert!(
            MD_JS.contains("SAFE_HREF"),
            "link targets must be checked against an allowlist of schemes"
        );
    }

    #[test]
    fn escaper_covers_quotes_for_attribute_context() {
        // Values are built inside double-quoted attributes, so the escaper has
        // to cover quotes as well as angle brackets. Escaping only &<> let a
        // quote-bearing value close the attribute and inject its own.
        let js = APP_JS;
        let charclass = js
            .lines()
            .find(|l| l.contains(".replace(/[") && l.contains("/g"))
            .expect("script defines the escaper");
        for needed in ['&', '<', '>', '"', '\''] {
            assert!(
                charclass.contains(needed),
                "esc() character class must cover {needed:?}: {charclass}"
            );
        }
        assert!(js.contains("&quot;"), "quote must map to &quot;");
        assert!(js.contains("&#39;"), "apostrophe must map to &#39;");
    }

    #[test]
    fn admin_endpoints_stay_wired() {
        let p = page();
        for hook in [
            "/v1/chat/completions",
            "/v1/status",
            "/v1/peers",
            "/v1/invite",
            "/v1/trust",
            "data-remove-peer",
            "data-revoke-peer",
            "set_default",
        ] {
            assert!(p.contains(hook), "console lost its {hook} wiring");
        }
    }

    /// Every form control needs an accessible name. Placeholders do not count:
    /// they are not reliably announced and they vanish once the field has
    /// content.
    #[test]
    fn every_form_control_has_an_accessible_name() {
        let ids: Vec<&str> = INDEX_HTML
            .match_indices("<input ")
            .chain(INDEX_HTML.match_indices("<select "))
            .chain(INDEX_HTML.match_indices("<textarea "))
            .filter_map(|(at, _)| {
                let tag = &INDEX_HTML[at..INDEX_HTML[at..].find('>').map(|e| at + e)?];
                let id_at = tag.find(r#"id=""#)? + 4;
                let rest = &tag[id_at..];
                Some(&rest[..rest.find('"')?])
            })
            .collect();

        assert!(
            ids.len() >= 3,
            "expected to find the console\'s form controls, found {ids:?}"
        );
        for id in ids {
            let labelled = INDEX_HTML.contains(&format!(r#"for="{id}""#));
            let aria = INDEX_HTML.contains(&format!(r#"aria-label="{id}""#))
                || INDEX_HTML.contains(&format!(r#"aria-labelledby="{id}""#));
            assert!(
                labelled || aria,
                "control #{id} has no <label for> and no aria-label"
            );
        }
    }

    /// Anything carrying a click handler must also be reachable by keyboard.
    /// The conversation rows were `div`s, so switching conversations was
    /// mouse-only while the destructive delete control beside them was not.
    #[test]
    fn interactive_rows_are_real_buttons() {
        assert!(
            !APP_JS.contains(r#"<div class="convo'"#),
            "a conversation row must be a button, not a div with a handler"
        );
        assert!(
            APP_JS.contains(r#"<button type="button" class="convo""#),
            "the conversation row is missing its button element"
        );
    }

    /// A tab set has to announce itself as one, or a screen reader hears three
    /// unrelated buttons with no indication of which view is current.
    #[test]
    fn the_tab_bar_is_marked_up_as_tabs() {
        assert!(INDEX_HTML.contains(r#"role="tablist""#));
        assert!(INDEX_HTML.contains(r#"role="tab""#));
        assert!(INDEX_HTML.contains(r#"role="tabpanel""#));
        assert!(INDEX_HTML.contains(r#"aria-controls="view-chat""#));
        assert!(
            APP_JS.contains("aria-selected"),
            "the selected tab must be updated, not only styled"
        );
        assert!(
            INDEX_HTML.contains("<h1"),
            "the document needs a top-level heading"
        );
    }

    /// Streaming must not rebuild the whole thread each frame: the cost grows
    /// with the conversation rather than with the tokens arriving, and a full
    /// repaint destroys any text selection in it.
    #[test]
    fn streaming_repaints_only_the_streaming_message() {
        assert!(
            APP_JS.contains("function paintStreamingMessage"),
            "streaming needs a scoped repaint path"
        );
        assert!(
            APP_JS.contains("paintStreamingMessage(true)"),
            "the streaming flush must use the scoped repaint, not renderThread"
        );
    }

    /// A failure is proxy diagnostics, not a turn the assistant took. Sending
    /// it back tells the model it said something it did not.
    #[test]
    fn failed_turns_are_kept_out_of_the_wire() {
        assert!(
            APP_JS.contains("if (m.streaming || m.error) return;"),
            "errored messages must be excluded when building the request"
        );
    }

    /// Deleting a conversation destroys the only copy of that data.
    #[test]
    fn deleting_a_conversation_is_confirmed() {
        let at = APP_JS
            .find("data-del")
            .and_then(|i| APP_JS[i..].find("getAttribute('data-del')").map(|j| i + j))
            .expect("the delete handler reads the id");
        let window = &APP_JS[at..(at + 700).min(APP_JS.len())];
        assert!(
            window.contains("confirm("),
            "delete must be confirmed before it destroys the conversation"
        );
    }

    /// The error slot is where an unreachable proxy is reported. Without a
    /// live region that message is shown but never announced.
    #[test]
    fn status_regions_are_announced() {
        assert!(INDEX_HTML.contains(r#"role="alert""#));
        assert!(INDEX_HTML.contains(r#"aria-live="polite""#));
    }

    /// Polling must stop while the tab is hidden and must not stack requests,
    /// so the loop reschedules itself after each pass rather than firing on a
    /// fixed interval regardless of what came back.
    #[test]
    fn poll_loop_is_self_scheduling_and_pauses_when_hidden() {
        assert!(
            !APP_JS.contains("setInterval("),
            "a fixed interval stacks requests and polls a hidden tab"
        );
        assert!(APP_JS.contains("document.hidden"));
        assert!(APP_JS.contains("visibilitychange"));
    }
}
