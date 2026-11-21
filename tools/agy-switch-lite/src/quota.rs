use crate::models::{now_unix, ModelQuota, QuotaBucket, QuotaData, QuotaGroup};
use crate::oauth::{hub_user_agent, shared_http_client};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;

const LOAD_PROJECT_ENDPOINTS: [&str; 2] = [
    "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
    "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal:loadCodeAssist",
];

const QUOTA_API_ENDPOINTS: [&str; 2] = [
    "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels",
    "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal:fetchAvailableModels",
];

const QUOTA_SUMMARY_ENDPOINTS: [&str; 2] = [
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
    "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal:retrieveUserQuotaSummary",
];

const TIER_REFRESH_TTL_SECONDS: i64 = 6 * 3600;

#[derive(Debug, Deserialize)]
struct Tier {
    #[serde(rename = "isDefault")]
    is_default: Option<bool>,
    id: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LoadProjectResponse {
    #[serde(rename = "cloudaicompanionProject")]
    project_id: Option<String>,
    #[serde(rename = "currentTier")]
    current_tier: Option<Tier>,
    #[serde(rename = "paidTier")]
    paid_tier: Option<Tier>,
    #[serde(rename = "allowedTiers")]
    allowed_tiers: Option<Vec<Tier>>,
    #[serde(rename = "ineligibleTiers")]
    ineligible_tiers: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
struct QuotaInfo {
    #[serde(rename = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime")]
    reset_time: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ModelInfo {
    #[serde(rename = "quotaInfo")]
    quota_info: Option<QuotaInfo>,
}

#[derive(Debug, Deserialize)]
struct QuotaResponse {
    #[serde(default)]
    models: HashMap<String, ModelInfo>,
}

#[derive(Debug, Deserialize)]
struct SummaryBucketRaw {
    #[serde(rename = "bucketId")]
    bucket_id: Option<String>,
    window: Option<String>,
    #[serde(rename = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime")]
    reset_time: Option<String>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SummaryGroupRaw {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    description: Option<String>,
    #[serde(default)]
    buckets: Vec<SummaryBucketRaw>,
}

#[derive(Debug, Deserialize)]
struct SummaryResponse {
    #[serde(default)]
    groups: Vec<SummaryGroupRaw>,
}

fn tier_label(t: &Tier) -> Option<String> {
    t.name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| t.id.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .map(str::to_string)
}

fn extract_subscription_tier(data: &LoadProjectResponse) -> Option<String> {
    if let Some(paid) = data.paid_tier.as_ref().and_then(tier_label) {
        return Some(paid);
    }
    let ineligible = data
        .ineligible_tiers
        .as_ref()
        .is_some_and(|v| !v.is_empty());
    let default_allowed = data.allowed_tiers.as_ref().and_then(|list| {
        list.iter()
            .find(|t| t.is_default == Some(true))
            .and_then(tier_label)
    });
    if !ineligible {
        data.current_tier
            .as_ref()
            .and_then(tier_label)
            .or(default_allowed)
    } else {
        default_allowed
            .or_else(|| data.current_tier.as_ref().and_then(tier_label))
            .map(|l| format!("{l} (Restricted)"))
    }
}

pub async fn fetch_project_and_tier(
    client: &reqwest::Client,
    access_token: &str,
    ua: &str,
) -> (Option<String>, Option<String>) {
    let meta = json!({"metadata": {"ideType": "ANTIGRAVITY"}});
    for ep in LOAD_PROJECT_ENDPOINTS {
        if let Ok(resp) = client
            .post(ep)
            .bearer_auth(access_token)
            .header(reqwest::header::USER_AGENT, ua)
            .json(&meta)
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(data) = resp.json::<LoadProjectResponse>().await {
                    let tier = extract_subscription_tier(&data);
                    return (data.project_id, tier);
                }
            }
        }
    }
    (None, None)
}

fn has_gemini_group(groups: &[QuotaGroup]) -> bool {
    groups.iter().any(|g| {
        let name = g.display_name.to_ascii_lowercase();
        (name.contains("gemini") && !name.contains("argon") && !name.contains("carbon"))
            || g.buckets.iter().any(|b| {
                let id = b.bucket_id.to_ascii_lowercase();
                id.starts_with("gemini-") && !id.contains("argon") && !id.contains("carbon")
            })
    })
}

async fn fetch_quota_summary(
    client: &reqwest::Client,
    access_token: &str,
    project_id: Option<&str>,
    ua: &str,
) -> Option<Vec<QuotaGroup>> {
    let proj = project_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("aicode-consumers");
    let primary_payload = json!({ "project": proj });
    let mut partial: Option<Vec<QuotaGroup>> = None;

    for ep in QUOTA_SUMMARY_ENDPOINTS {
        let attempts = [
            (ua, primary_payload.clone()),
            ("antigravity", primary_payload.clone()),
            (ua, json!({})),
        ];
        for (idx, (attempt_ua, payload)) in attempts.iter().enumerate() {
            let Ok(resp) = client
                .post(ep)
                .bearer_auth(access_token)
                .header(reqwest::header::USER_AGENT, *attempt_ua)
                .json(payload)
                .send()
                .await
            else {
                break;
            };
            let status = resp.status();
            if status == reqwest::StatusCode::FORBIDDEN && idx + 1 < attempts.len() {
                continue;
            }
            if !status.is_success() {
                break;
            }
            let Ok(raw) = resp.json::<SummaryResponse>().await else {
                break;
            };
            let groups: Vec<QuotaGroup> = raw
                .groups
                .into_iter()
                .map(|g| QuotaGroup {
                    display_name: g.display_name.unwrap_or_default(),
                    description: g.description,
                    buckets: g
                        .buckets
                        .into_iter()
                        .map(|b| {
                            let known = b
                                .remaining_fraction
                                .is_some_and(|f| f.is_finite() && (0.0..=1.0).contains(&f));
                            QuotaBucket {
                                bucket_id: b.bucket_id.unwrap_or_default(),
                                window: b.window.unwrap_or_default(),
                                remaining_fraction: b.remaining_fraction.unwrap_or(0.0),
                                remaining_fraction_known: Some(known),
                                reset_time: b.reset_time.unwrap_or_default(),
                                display_name: b.display_name,
                                description: b.description,
                            }
                        })
                        .collect(),
                })
                .collect();
            if groups.iter().all(|g| g.buckets.is_empty()) {
                break;
            }
            if has_gemini_group(&groups) {
                return Some(groups);
            }
            if partial.is_none() {
                partial = Some(groups);
            }
            if *attempt_ua == "antigravity" && idx + 1 < attempts.len() {
                continue;
            }
            break;
        }
    }
    partial
}

async fn fetch_available_models(
    client: &reqwest::Client,
    access_token: &str,
    project_id: Option<&str>,
    ua: &str,
) -> Result<QuotaData, String> {
    let base_payload = if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
        json!({ "project": pid })
    } else {
        json!({})
    };

    let mut last_err = "Quota fetch failed".to_string();
    for (idx, ep) in QUOTA_API_ENDPOINTS.iter().enumerate() {
        let has_next = idx + 1 < QUOTA_API_ENDPOINTS.len();
        let mut payload = base_payload.clone();
        let mut retried_no_proj = false;
        loop {
            match client
                .post(*ep)
                .bearer_auth(access_token)
                .header(reqwest::header::USER_AGENT, ua)
                .json(&payload)
                .send()
                .await
            {
                Ok(resp) => {
                    let status = resp.status();
                    if status == reqwest::StatusCode::FORBIDDEN {
                        if payload.get("project").is_some() && !retried_no_proj {
                            payload = json!({});
                            retried_no_proj = true;
                            continue;
                        }
                        if has_next {
                            break;
                        }
                        let mut q = QuotaData::new();
                        q.is_forbidden = true;
                        return Ok(q);
                    }
                    if !status.is_success() {
                        last_err = format!("Quota API HTTP {status}");
                        if has_next {
                            break;
                        }
                        return Err(last_err);
                    }
                    let parsed = resp
                        .json::<QuotaResponse>()
                        .await
                        .map_err(|e| format!("Quota JSON parse failed: {e}"))?;
                    let mut q = QuotaData::new();
                    q.last_updated = now_unix();
                    for (name, info) in parsed.models {
                        if !["gemini", "claude", "gpt", "image", "imagen"]
                            .iter()
                            .any(|p| name.starts_with(p))
                        {
                            continue;
                        }
                        let frac = info
                            .quota_info
                            .as_ref()
                            .and_then(|qi| qi.remaining_fraction)
                            .filter(|f| f.is_finite() && (0.0..=1.0).contains(f));
                        q.models.push(ModelQuota {
                            name,
                            percentage: frac.map(|f| (f * 100.0).round() as i32).unwrap_or(0),
                            percentage_known: Some(frac.is_some()),
                            reset_time: info
                                .quota_info
                                .and_then(|qi| qi.reset_time)
                                .unwrap_or_default(),
                        });
                    }
                    return Ok(q);
                }
                Err(e) => {
                    last_err = format!("Quota network error: {e}");
                    break;
                }
            }
        }
    }
    Err(last_err)
}

fn force_full_refresh() -> bool {
    matches!(
        std::env::var("AGY_SWITCH_FULL_REFRESH")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

pub async fn fetch_quota(
    access_token: &str,
    cached_project_id: Option<&str>,
    cached_tier: Option<&str>,
    cached_tier_updated_at: Option<i64>,
) -> Result<(QuotaData, Option<String>), String> {
    let client = shared_http_client()?;
    let ua = hub_user_agent();
    let clean_cached_pid = cached_project_id.map(str::trim).filter(|s| !s.is_empty());
    let clean_cached_tier = cached_tier.map(str::trim).filter(|s| !s.is_empty());
    let full = force_full_refresh();
    let now = now_unix();
    let tier_is_fresh = clean_cached_tier.is_some()
        && cached_tier_updated_at.is_some_and(|ts| ts > 0 && now.saturating_sub(ts) < TIER_REFRESH_TTL_SECONDS);

    // Ultra-fast path: cached project_id + fresh tier -> ONLY 1 lightweight retrieveUserQuotaSummary POST!
    // Falls back to fetchAvailableModels only if summary fails or returns no buckets.
    if let Some(pid) = clean_cached_pid {
        if !full && tier_is_fresh {
            if let Some(groups) = fetch_quota_summary(client, access_token, Some(pid), &ua).await {
                let mut q = QuotaData::new();
                q.last_updated = now_unix();
                q.subscription_tier = clean_cached_tier.map(str::to_string);
                q.tier_updated_at = cached_tier_updated_at;
                q.quota_groups = Some(groups);
                return Ok((q, Some(pid.to_string())));
            }
            let mut q = fetch_available_models(client, access_token, Some(pid), &ua).await?;
            q.subscription_tier = clean_cached_tier.map(str::to_string);
            q.tier_updated_at = cached_tier_updated_at;
            return Ok((q, Some(pid.to_string())));
        }

        // Cached project_id exists, but tier is missing/stale (or full refresh requested):
        // run loadCodeAssist + retrieveUserQuotaSummary concurrently on the same daily host,
        // and only fetch fetchAvailableModels if summary failed or full refresh was forced.
        let ((fetched_pid, fetched_tier), groups) = tokio::join!(
            fetch_project_and_tier(client, access_token, &ua),
            fetch_quota_summary(client, access_token, Some(pid), &ua),
        );
        let project_id = fetched_pid.or_else(|| Some(pid.to_string()));
        let resolved_tier = fetched_tier
            .clone()
            .or_else(|| clean_cached_tier.map(str::to_string));
        let resolved_tier_ts = if fetched_tier.is_some() {
            Some(now_unix())
        } else {
            cached_tier_updated_at
        };

        if !full {
            if let Some(groups) = groups {
                let mut q = QuotaData::new();
                q.last_updated = now_unix();
                q.subscription_tier = resolved_tier;
                q.tier_updated_at = resolved_tier_ts;
                q.quota_groups = Some(groups);
                return Ok((q, project_id));
            }
        }

        let mut q = fetch_available_models(client, access_token, project_id.as_deref(), &ua).await?;
        q.subscription_tier = resolved_tier;
        q.tier_updated_at = resolved_tier_ts;
        if !q.is_forbidden {
            q.quota_groups = groups;
        }
        return Ok((q, project_id));
    }

    // First-time account without cached project_id: resolve project_id + tier first, then fetch summary
    // (only fall back to fetchAvailableModels if summary unavailable or full refresh requested).
    let (fetched_pid, fetched_tier) = fetch_project_and_tier(client, access_token, &ua).await;
    let project_id = fetched_pid;
    let resolved_tier = fetched_tier
        .clone()
        .or_else(|| clean_cached_tier.map(str::to_string));
    let resolved_tier_ts = if fetched_tier.is_some() {
        Some(now_unix())
    } else {
        cached_tier_updated_at
    };

    let groups = fetch_quota_summary(client, access_token, project_id.as_deref(), &ua).await;
    if !full {
        if let Some(groups) = groups {
            let mut q = QuotaData::new();
            q.last_updated = now_unix();
            q.subscription_tier = resolved_tier;
            q.tier_updated_at = resolved_tier_ts;
            q.quota_groups = Some(groups);
            return Ok((q, project_id));
        }
    }

    let mut q = fetch_available_models(client, access_token, project_id.as_deref(), &ua).await?;
    q.subscription_tier = resolved_tier;
    q.tier_updated_at = resolved_tier_ts;
    if !q.is_forbidden {
        q.quota_groups = groups;
    }
    Ok((q, project_id))
}
