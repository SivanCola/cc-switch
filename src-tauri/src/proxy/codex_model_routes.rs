//! Codex Desktop model-menu routing.
//!
//! A merged Codex model catalog can expose stable, provider-qualified model
//! slugs while keeping the active Codex provider as the built-in `openai`.
//! This module resolves those slugs to an exact CC Switch provider and records
//! the real upstream model without changing Codex session metadata.

use crate::error::AppError;
use crate::provider::{LocalProxyRequestOverrides, Provider};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;

pub const CODEX_MODEL_ROUTES_FILENAME: &str = "codex-model-routes.json";
pub const CODEX_MODEL_ROUTES_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexModelRouteCapabilities {
    #[serde(default)]
    pub goal_mode: bool,
    #[serde(default)]
    pub remote_compaction: bool,
    #[serde(default)]
    pub web_search: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexModelRoute {
    pub slug: String,
    pub provider_id: String,
    pub upstream_model: String,
    #[serde(default)]
    pub capabilities: CodexModelRouteCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexModelRouteManifest {
    pub version: u32,
    pub native_provider_id: String,
    #[serde(default)]
    pub routes: Vec<CodexModelRoute>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexModelRouteResolution {
    /// No manifest is installed. Preserve CC Switch's existing current-provider
    /// routing behavior.
    Disabled,
    /// The model slug is not in the custom route table. Send it through the
    /// fixed official provider without rewriting the model.
    Native { provider_id: String },
    /// Exact custom slug match.
    Routed(CodexModelRoute),
}

pub fn manifest_path() -> PathBuf {
    crate::config::get_app_config_dir().join(CODEX_MODEL_ROUTES_FILENAME)
}

pub fn resolve(request_model: &str) -> Result<CodexModelRouteResolution, AppError> {
    let path = manifest_path();
    if !path.exists() {
        return Ok(CodexModelRouteResolution::Disabled);
    }

    let text = std::fs::read_to_string(&path).map_err(|error| AppError::io(&path, error))?;
    let manifest: CodexModelRouteManifest =
        serde_json::from_str(&text).map_err(|error| AppError::json(&path, error))?;
    resolve_from_manifest(&manifest, request_model)
}

pub fn resolve_from_manifest(
    manifest: &CodexModelRouteManifest,
    request_model: &str,
) -> Result<CodexModelRouteResolution, AppError> {
    validate_manifest(manifest)?;

    if let Some(route) = manifest
        .routes
        .iter()
        .find(|route| route.slug == request_model)
    {
        return Ok(CodexModelRouteResolution::Routed(route.clone()));
    }

    Ok(CodexModelRouteResolution::Native {
        provider_id: manifest.native_provider_id.clone(),
    })
}

pub fn validate_manifest(manifest: &CodexModelRouteManifest) -> Result<(), AppError> {
    if manifest.version != CODEX_MODEL_ROUTES_VERSION {
        return Err(AppError::Config(format!(
            "Unsupported Codex model route manifest version: {} (expected {})",
            manifest.version, CODEX_MODEL_ROUTES_VERSION
        )));
    }

    if manifest.native_provider_id.trim().is_empty() {
        return Err(AppError::Config(
            "Codex model route manifest native_provider_id must not be empty".to_string(),
        ));
    }

    let mut slugs = HashSet::new();
    for route in &manifest.routes {
        if route.slug.trim().is_empty()
            || route.provider_id.trim().is_empty()
            || route.upstream_model.trim().is_empty()
        {
            return Err(AppError::Config(
                "Codex model route slug, provider_id and upstream_model must not be empty"
                    .to_string(),
            ));
        }
        if !slugs.insert(route.slug.as_str()) {
            return Err(AppError::Config(format!(
                "Duplicate Codex model route slug: {}",
                route.slug
            )));
        }
    }

    Ok(())
}

/// Clone-time provider projection for a routed request.
///
/// `local_proxy_request_overrides` is applied by the forwarder after protocol
/// conversion, so the selected route's real model remains authoritative for
/// native Responses, Responses→Chat and Responses→Anthropic providers alike.
pub fn apply_route_to_provider(provider: &mut Provider, route: &CodexModelRoute) {
    let meta = provider.meta.get_or_insert_default();
    let overrides = meta
        .local_proxy_request_overrides
        .get_or_insert_with(LocalProxyRequestOverrides::default);
    let mut body = overrides.body.take().unwrap_or_else(|| json!({}));
    if !body.is_object() {
        body = json!({});
    }
    body["model"] = Value::String(route.upstream_model.clone());
    overrides.body = Some(body);
}

/// Preserve the sanitization performed by the retired Node router before the
/// request enters CC Switch's normal protocol-specific transformation path.
pub fn sanitize_routed_request_body(
    body: &mut Value,
    route: &CodexModelRoute,
    is_compact_request: bool,
) -> Result<(), AppError> {
    let Some(root) = body.as_object_mut() else {
        return Err(AppError::InvalidInput(
            "Codex Responses request body must be a JSON object".to_string(),
        ));
    };

    root.insert(
        "model".to_string(),
        Value::String(route.upstream_model.clone()),
    );
    root.remove("service_tier");
    root.remove("safety_identifier");

    if is_compact_request {
        root.remove("store");
        if !route.capabilities.remote_compaction {
            return Err(AppError::InvalidInput(format!(
                "Model route '{}' does not support remote compaction",
                route.slug
            )));
        }
    } else {
        root.insert("store".to_string(), Value::Bool(false));
    }

    if !route.capabilities.web_search && contains_web_search_tool(root.get("tools")) {
        return Err(AppError::InvalidInput(format!(
            "Model route '{}' does not support hosted web_search",
            route.slug
        )));
    }

    Ok(())
}

fn contains_web_search_tool(tools: Option<&Value>) -> bool {
    tools.and_then(Value::as_array).is_some_and(|items| {
        items.iter().any(|tool| {
            tool.get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| matches!(kind, "web_search" | "web_search_preview"))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderMeta;

    fn manifest() -> CodexModelRouteManifest {
        CodexModelRouteManifest {
            version: CODEX_MODEL_ROUTES_VERSION,
            native_provider_id: "codex-official".to_string(),
            routes: vec![CodexModelRoute {
                slug: "ccswitch-vendor--gpt-x".to_string(),
                provider_id: "vendor-provider".to_string(),
                upstream_model: "gpt-x".to_string(),
                capabilities: CodexModelRouteCapabilities {
                    goal_mode: true,
                    remote_compaction: true,
                    web_search: false,
                },
            }],
        }
    }

    #[test]
    fn resolves_only_exact_custom_slugs() {
        assert!(matches!(
            resolve_from_manifest(&manifest(), "ccswitch-vendor--gpt-x").unwrap(),
            CodexModelRouteResolution::Routed(route)
                if route.provider_id == "vendor-provider"
        ));
        assert!(matches!(
            resolve_from_manifest(&manifest(), "gpt-x").unwrap(),
            CodexModelRouteResolution::Native { provider_id }
                if provider_id == "codex-official"
        ));
    }

    #[test]
    fn rejects_duplicate_slugs() {
        let mut duplicate = manifest();
        duplicate.routes.push(duplicate.routes[0].clone());
        assert!(validate_manifest(&duplicate)
            .unwrap_err()
            .to_string()
            .contains("Duplicate"));
    }

    #[test]
    fn route_projection_preserves_existing_provider_overrides() {
        let mut provider = Provider::with_id(
            "vendor-provider".to_string(),
            "Vendor".to_string(),
            json!({}),
            None,
        );
        provider.meta = Some(ProviderMeta {
            local_proxy_request_overrides: Some(LocalProxyRequestOverrides {
                headers: [("x-vendor".to_string(), "enabled".to_string())]
                    .into_iter()
                    .collect(),
                body: Some(json!({"temperature": 0.2})),
            }),
            ..ProviderMeta::default()
        });

        apply_route_to_provider(&mut provider, &manifest().routes[0]);

        let overrides = provider
            .meta
            .unwrap()
            .local_proxy_request_overrides
            .unwrap();
        assert_eq!(overrides.headers["x-vendor"], "enabled");
        assert_eq!(overrides.body.as_ref().unwrap()["temperature"], 0.2);
        assert_eq!(overrides.body.as_ref().unwrap()["model"], "gpt-x");
    }

    #[test]
    fn routed_compaction_removes_store_and_openai_only_tuning() {
        let route = &manifest().routes[0];
        let mut body = json!({
            "model": route.slug,
            "input": "hello",
            "store": true,
            "service_tier": "priority",
            "safety_identifier": "private"
        });

        sanitize_routed_request_body(&mut body, route, true).unwrap();

        assert_eq!(body["model"], "gpt-x");
        assert!(body.get("store").is_none());
        assert!(body.get("service_tier").is_none());
        assert!(body.get("safety_identifier").is_none());
    }

    #[test]
    fn unsupported_web_search_fails_closed() {
        let route = &manifest().routes[0];
        let mut body = json!({
            "model": route.slug,
            "tools": [{"type": "web_search"}]
        });

        let error = sanitize_routed_request_body(&mut body, route, false).unwrap_err();
        assert!(error
            .to_string()
            .contains("does not support hosted web_search"));
    }
}
