use crate::cdp::Cdp;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use spotcore_core::Error;
use std::sync::atomic::{AtomicBool, Ordering};

/// Browser-side playback behavior. Existing-tab attachment never opts into a reload implicitly.
#[derive(Debug, Clone)]
pub struct WebPlayerOptions {
    /// Require the minimal UI in known player builds; startup fails if it cannot be verified.
    /// Enabling this navigates or reloads the tab once.
    pub minimal_ui: bool,
    /// Connect name for managed Web playback; `None` keeps Spotify's own label.
    pub device_name: Option<String>,
}
impl Default for WebPlayerOptions {
    fn default() -> Self {
        Self {
            minimal_ui: true,
            device_name: Some("SpotCore".into()),
        }
    }
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphabetic()
                || byte == b'_'
                || byte == b'$'
                || (index > 0 && byte.is_ascii_digit())
        })
}

pub(crate) fn minimal_script(source: &str) -> Option<String> {
    const FLAGS: &str = ".getFeatureFlags(),";
    const REGISTRY: &str = ".getRegistry()";
    let mut matches = source.match_indices(FLAGS);
    let (flags, _) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let start = source[..flags].rfind("let ")?;
    let (platform, initialization) = source[start + 4..flags].split_once("=await ")?;
    let (factory, feature_binding) = initialization.split_once("(),")?;
    let (features, owner) = feature_binding.split_once('=')?;
    if ![platform, factory, features].into_iter().all(identifier) || owner != platform {
        return None;
    }
    let tail = &source[flags + FLAGS.len()..];
    let (registry_binding, _) = tail.split_once(REGISTRY)?;
    let (registry, owner) = registry_binding.split_once('=')?;
    if !identifier(registry)
        || owner != platform
        || platform == features
        || platform == registry
        || features == registry
    {
        return None;
    }
    let end = flags + FLAGS.len() + registry_binding.len() + REGISTRY.len();
    let replacement = format!(
        "let {platform}=await {factory}();window.__spotcorePlatform={platform};return;let {features}={platform}.getFeatureFlags(),{registry}={platform}.getRegistry()"
    );
    let mut rewritten = String::with_capacity(source.len() + replacement.len());
    rewritten.push_str(&source[..start]);
    rewritten.push_str(&replacement);
    rewritten.push_str(&source[end..]);
    Some(rewritten)
}

pub(crate) async fn intercept(cdp: &Cdp, params: &Value, minimal: &AtomicBool) -> bool {
    let Some(id) = params["requestId"].as_str() else {
        return false;
    };
    let mut large = false;
    let result = async {
        let url = params["request"]["url"].as_str().and_then(|url| url::Url::parse(url).ok())
            .ok_or(Error::InvalidInput("invalid intercepted Web player URL"))?;
        if url.scheme() != "https"
            || !url.host_str().is_some_and(|h| h.ends_with(".spotifycdn.com"))
            || !url.path().starts_with("/cdn/build/web-player/web-player.")
            || !minimal.load(Ordering::Relaxed)
        {
            return Err(Error::InvalidInput("intercepted request is not an eligible Web player bundle"));
        }
        let status = params["responseStatusCode"].as_u64().filter(|n| (200..300).contains(n))
            .ok_or(Error::Backend("Web player bundle response was not successful".into()))?;
        let response = cdp.request("Fetch.getResponseBody", json!({"requestId":id})).await?;
        let body = response["body"].as_str().ok_or(Error::Backend("Web player bundle body is missing".into()))?;
        let bytes = if response["base64Encoded"] == true {
            STANDARD.decode(body).map_err(|_| Error::Backend("Web player bundle encoding is invalid".into()))?
        } else { body.as_bytes().to_vec() };
        large = bytes.len() > 1024 * 1024;
        let source = String::from_utf8(bytes).map_err(|_| Error::Backend("Web player bundle is not UTF-8".into()))?;
        let output = minimal_script(&source).ok_or(Error::Backend("Spotify Web player bootstrap is not recognized".into()))?;
        let headers: Vec<Value> = params["responseHeaders"].as_array()
            .ok_or(Error::Backend("Web player response headers are missing".into()))?
            .iter().filter(|h| {
                !h["name"].as_str().is_some_and(|n| ["content-length", "content-encoding", "etag"].iter().any(|k| n.eq_ignore_ascii_case(k)))
            }).cloned().collect();
        cdp.request("Fetch.fulfillRequest", json!({"requestId":id,"responseCode":status,"responseHeaders":headers,"body":STANDARD.encode(output)})).await?;
        Ok::<_, Error>(())
    }.await;
    let applied = result.is_ok();
    if let Err(error) = result {
        log::warn!("Minimal Web player rewrite was not applied: {error}");
        if let Err(error) = cdp
            .request(
                "Fetch.failRequest",
                json!({"requestId":id,"errorReason":"Aborted"}),
            )
            .await
        {
            log::warn!("Could not abort the unmodified Web player bundle: {error}");
        }
    }
    if large {
        release_bundle_buffers();
    }
    applied
}

pub(crate) fn release_bundle_buffers() {
    // Return the temporary bundle/base64 buffers instead of retaining them in the SDK process.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0);
    }
}

pub(crate) async fn navigate(cdp: &Cdp) -> Result<(), spotcore_core::Error> {
    let tree = cdp.request("Page.getFrameTree", json!({})).await?;
    if tree["frameTree"]["frame"]["url"] == "about:blank" {
        cdp.request(
            "Page.navigate",
            json!({"url":"https://open.spotify.com/preferences"}),
        )
        .await?;
    } else {
        cdp.request("Page.reload", json!({"ignoreCache":true}))
            .await?;
    }
    Ok(())
}

pub(crate) async fn optimized_navigation(
    cdp: &Cdp,
    endpoint: &str,
    target_id: Option<&str>,
    minimal: &AtomicBool,
) -> Result<(), spotcore_core::Error> {
    if !minimal.load(Ordering::Relaxed) {
        return navigate(cdp).await;
    }
    // Isolate the large bundle buffers from the long-lived control connection.
    let patcher = Cdp::connect(endpoint, target_id, true).await?;
    let mut events = patcher.subscribe();
    let result = async {
        patcher.request("Page.enable", json!({})).await?;
        patcher.request("Fetch.enable", json!({"patterns":[{"urlPattern":"*cdn/build/web-player/web-player.*.js","requestStage":"Response"}]})).await?;
        navigate(cdp).await?;
        let patched = tokio::time::timeout(std::time::Duration::from_secs(65), async {
            while let Ok(packet) = events.recv().await {
                if packet["method"] == "Fetch.requestPaused" {
                    return intercept(&patcher, &packet["params"], minimal).await;
                }
            }
            false
        }).await;
        match patched {
            Ok(true) => {
                log::debug!("Minimal Web player bundle rewrite applied");
                Ok(())
            },
            Ok(false) => Err(Error::Backend("minimal Web player bundle rewrite failed".into())),
            Err(_) => Err(Error::Timeout),
        }
    }.await;
    if result.is_err() {
        // Disabling Fetch resumes paused requests; stop this navigation first.
        let _ = cdp.request("Page.stopLoading", json!({})).await;
    }
    let _ = patcher.request("Fetch.disable", json!({})).await;
    patcher.close().await;
    release_bundle_buffers();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires an isolated browser with a failing bundle in SPOTCORE_TEST_CDP"]
    async fn real_browser_rejects_unusable_bootstrap() {
        let endpoint = std::env::var("SPOTCORE_TEST_CDP").expect("isolated endpoint required");
        let cdp = Cdp::connect(&endpoint, None, true).await.unwrap();
        cdp.request("Page.enable", json!({})).await.unwrap();
        assert!(
            optimized_navigation(&cdp, &endpoint, None, &AtomicBool::new(true))
                .await
                .is_err()
        );
        let result = cdp
            .request(
                "Runtime.evaluate",
                json!({"expression":"!!window.__fullUI", "returnByValue":true}),
            )
            .await
            .unwrap();
        assert_eq!(result["result"]["value"], false);
        cdp.close().await;
    }

    #[tokio::test]
    #[ignore = "requires an isolated browser endpoint in SPOTCORE_TEST_CDP"]
    async fn real_browser_executes_minimal_bootstrap() {
        let endpoint = std::env::var("SPOTCORE_TEST_CDP").expect("isolated endpoint required");
        let mut cdp = Cdp::connect(&endpoint, None, true).await.unwrap();
        cdp.request("Page.enable", json!({})).await.unwrap();
        cdp.request("Network.enable", json!({})).await.unwrap();
        cdp.request("Network.setBypassServiceWorker", json!({"bypass":true}))
            .await
            .unwrap();
        let minimal = AtomicBool::new(true);
        for attempt in 0..2 {
            if attempt == 1 {
                cdp.close().await;
                cdp = Cdp::connect(&endpoint, None, true).await.unwrap();
            }
            optimized_navigation(&cdp, &endpoint, None, &minimal)
                .await
                .unwrap();
            let runtime = tokio::time::timeout(std::time::Duration::from_secs(65), async {
                loop {
                    let result = cdp.request("Runtime.evaluate", json!({
                        "expression":"({minimal:!!window.__spotcorePlatform,full:!!window.__fullUI})",
                        "returnByValue":true
                    })).await.unwrap();
                    let value = result["result"]["value"].clone();
                    if value["minimal"] == true || value["full"] == true { break value; }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }).await.expect("runtime marker never arrived");
            assert_eq!(runtime["minimal"], true, "browser must execute the rewrite");
            assert_eq!(runtime["full"], false, "full UI must not execute");
        }
        cdp.close().await;
    }

    #[test]
    fn current_bootstrap_with_renamed_platform_is_minimized() {
        let source = "async function bootstrap(){let s=await I4(),l=s.getFeatureFlags(),u=s.getRegistry(),E=s.getSession(),v=s.getHistory();startUI(s)}";
        let rewritten = minimal_script(source).expect("current Spotify bootstrap must match");
        assert!(rewritten.contains("let s=await I4();window.__spotcorePlatform=s;return;let l=s.getFeatureFlags(),u=s.getRegistry(),E=s.getSession()"));
    }

    #[test]
    fn renamed_bindings_require_the_same_platform_and_simple_identifiers() {
        let source = "let platform_2=await $factory(),flags_3=platform_2.getFeatureFlags(),registry_4=platform_2.getRegistry(),rest=platform_2.getSession();";
        assert!(
            minimal_script(source)
                .unwrap()
                .contains("window.__spotcorePlatform=platform_2;return;")
        );
        for source in [
            "let s=await I4(),l=o.getFeatureFlags(),u=s.getRegistry();",
            "let s=await I4(),l=s.getFeatureFlags(),u=o.getRegistry();",
            "let s=await I4(),s=s.getFeatureFlags(),u=s.getRegistry();",
            "let s=await I4(),l=s.getFeatureFlags(),l=s.getRegistry();",
            "let s=await obj.factory(),l=s.getFeatureFlags(),u=s.getRegistry();",
            "let s=await I4(),l=s.getFeatureFlags(),u=evil();s.getRegistry();",
        ] {
            assert!(
                minimal_script(source).is_none(),
                "must not rewrite {source}"
            );
        }
        assert!(minimal_script(&source.repeat(2)).is_none());
    }

    #[test]
    fn unknown_or_ambiguous_bootstrap_is_unchanged() {
        assert!(minimal_script("new Spotify build").is_none());
        for factory in ["TT", "TE", "$platform_1"] {
            let current = format!(
                "let o=await {factory}(),l=o.getFeatureFlags(),u=o.getRegistry(),v=o.getSession();"
            );
            assert!(minimal_script(&current).unwrap().contains(&format!(
                "await {factory}();window.__spotcorePlatform=o;return;"
            )));
        }
        assert!(
            minimal_script("let o=await malicious.call(),l=o.getFeatureFlags(),u=o.getRegistry()")
                .is_none()
        );
        let source = "let o=await TE(),l=o.getFeatureFlags(),u=o.getRegistry();";
        assert!(minimal_script(&source.repeat(2)).is_none());
        assert!(
            minimal_script(source)
                .unwrap()
                .contains("window.__spotcorePlatform=o;return;")
        );
    }
}
