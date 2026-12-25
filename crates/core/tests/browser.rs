use hypersession_core::{
    BROWSER_LIST_MAX_TABS, BrowserBackend, BrowserError, BrowserHideResult, BrowserTab,
    NoopBrowserBackend, normalize_web_tabs, validate_web_url,
};

fn tab(id: i64, window_id: i64, url: &str, active: bool) -> BrowserTab {
    BrowserTab {
        tab_id: id,
        window_id,
        title: format!("Tab {id}"),
        url: url.to_string(),
        active,
    }
}

#[test]
fn validate_web_url_accepts_http_https_localhost_ipv4_ipv6_and_trims() {
    assert_eq!(
        validate_web_url("https://example.com").unwrap(),
        "https://example.com"
    );
    assert_eq!(
        validate_web_url("  http://example.com/path?a=1#top  ").unwrap(),
        "http://example.com/path?a=1#top"
    );
    assert_eq!(
        validate_web_url("http://localhost:3000/dashboard").unwrap(),
        "http://localhost:3000/dashboard"
    );
    assert_eq!(
        validate_web_url("http://127.0.0.1:8080/api").unwrap(),
        "http://127.0.0.1:8080/api"
    );
    assert_eq!(
        validate_web_url("http://[::1]:5173/").unwrap(),
        "http://[::1]:5173/"
    );
    assert_eq!(
        validate_web_url("HTTPS://Example.COM/foo").unwrap(),
        "HTTPS://Example.COM/foo"
    );
}

#[test]
fn validate_web_url_rejects_empty_control_chars_and_non_web_schemes() {
    let invalid_urls = [
        "",
        "   ",
        "http://example.com/\nfoo",
        "http://example.com/foo\rbar",
        "http://example.com/\tbar",
        "http://example.com/foo bar",
        "file:///etc/passwd",
        "chrome://settings",
        "chrome-extension://abcdef/popup.html",
        "javascript:alert(1)",
        "data:text/html,<h1>hi</h1>",
        "about:blank",
        "ftp://example.com/file",
        "example.com",
        "http://",
        "https:///only-path",
        "http://:8080",
        "http://[::1",
        "http://[]/path",
    ];
    for url in invalid_urls {
        let err = validate_web_url(url).expect_err(&format!("expected rejection for {url:?}"));
        assert!(
            matches!(err, BrowserError::InvalidUrl(_)),
            "expected InvalidUrl for {url:?}, got {err:?}"
        );
    }
}

#[test]
fn normalize_web_tabs_filters_non_web_orders_active_first_and_caps_at_25() {
    let mut tabs = vec![
        tab(1, 10, "chrome://settings", true),
        tab(2, 10, "https://one.example", false),
        tab(3, 10, "file:///tmp/a.html", false),
        tab(4, 10, "http://localhost:3000", true),
        tab(5, 10, "about:blank", false),
        tab(6, 10, "https://two.example", false),
        tab(7, 20, "https://three.example", true),
    ];
    for id in 8..=35 {
        tabs.push(tab(id, 20, &format!("https://site-{id}.example"), false));
    }

    // 32 valid web tabs: ids 2, 4, 6, 7, and 8..=35 (4 + 28 = 32)
    let result = normalize_web_tabs(tabs);
    assert_eq!(result.total_count, 32);
    assert!(result.truncated);
    assert_eq!(result.tabs.len(), BROWSER_LIST_MAX_TABS);
    assert_eq!(result.tabs[0].tab_id, 4);
    assert_eq!(result.tabs[1].tab_id, 7);
    assert_eq!(result.tabs[2].tab_id, 2);
    assert_eq!(result.tabs[3].tab_id, 6);
    assert_eq!(result.tabs[4].tab_id, 8);
    assert!(result.tabs.iter().all(|t| {
        t.url.starts_with("http://") || t.url.starts_with("https://")
    }));
}

#[test]
fn normalize_web_tabs_exact_cap_is_not_truncated() {
    let tabs: Vec<BrowserTab> = (1..=BROWSER_LIST_MAX_TABS as i64)
        .map(|id| tab(id, 1, &format!("https://s{id}.example"), id == 10))
        .collect();
    let result = normalize_web_tabs(tabs);
    assert_eq!(result.total_count, BROWSER_LIST_MAX_TABS);
    assert!(!result.truncated);
    assert_eq!(result.tabs.len(), BROWSER_LIST_MAX_TABS);
    assert_eq!(result.tabs[0].tab_id, 10);
}

#[tokio::test]
async fn noop_browser_backend_hide_is_safe_and_other_ops_return_not_connected() {
    let backend = NoopBrowserBackend;
    let hide = backend.hide().await.unwrap();
    assert_eq!(
        hide,
        BrowserHideResult {
            hidden: false,
            compositor_active: false,
        }
    );
    assert!(matches!(
        backend.list_tabs().await,
        Err(BrowserError::NotConnected(_))
    ));
    assert!(matches!(
        backend.focus_tab(1).await,
        Err(BrowserError::NotConnected(_))
    ));
    assert!(matches!(
        backend.close_tab(1).await,
        Err(BrowserError::NotConnected(_))
    ));
}
