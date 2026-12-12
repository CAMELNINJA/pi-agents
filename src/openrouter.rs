//! OpenRouter API integration for checking account credits/balance.

use anyhow::{anyhow, Result};
use reqwest::Client;
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const OPENROUTER_CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";
const OPENROUTER_AUTH_KEY_URL: &str = "https://openrouter.ai/api/v1/auth/key";
const CACHE_DURATION: Duration = Duration::from_secs(300); // 5 minutes

#[derive(Debug, Clone, Deserialize)]
struct CreditsResponse {
    data: CreditsData,
}

#[derive(Debug, Clone, Deserialize)]
struct CreditsData {
    total_credits: f64,
    total_usage: f64,
}

#[derive(Debug, Clone, Deserialize)]
struct AuthKeyResponse {
    data: AuthKeyData,
}

#[derive(Debug, Clone, Deserialize)]
struct AuthKeyData {
    label: Option<String>,
    limit: Option<f64>,
    usage: Option<f64>,
    is_free_trial: Option<bool>,
    #[serde(rename = "rate_limit")]
    rate_limit: Option<RateLimit>,
}

#[derive(Debug, Clone, Deserialize)]
struct RateLimit {
    requests: Option<u32>,
    interval: Option<String>,
}

/// Cached OpenRouter balance information.
#[derive(Debug, Clone, Default)]
pub struct OpenRouterBalance {
    pub credits_remaining: Option<f64>,
    pub credits_used: Option<f64>,
    pub credits_limit: Option<f64>,
    pub is_free_trial: Option<bool>,
    pub last_fetched: Option<Instant>,
    pub error: Option<String>,
}

impl OpenRouterBalance {
    /// Check if the cached balance is still fresh.
    pub fn is_fresh(&self) -> bool {
        self.last_fetched
            .map(|t| t.elapsed() < CACHE_DURATION)
            .unwrap_or(false)
    }

    /// Format the balance for display in a status line.
    pub fn format_short(&self) -> Option<String> {
        if let (Some(remaining), Some(limit)) = (self.credits_remaining, self.credits_limit) {
            if limit > 0.0 {
                let pct = (remaining / limit * 100.0).round() as u32;
                return Some(format!("OR: ${:.2} ({}%)", remaining, pct));
            }
            return Some(format!("OR: ${:.2}", remaining));
        }
        if let Some(remaining) = self.credits_remaining {
            return Some(format!("OR: ${:.2}", remaining));
        }
        if let Some(used) = self.credits_used {
            if let Some(limit) = self.credits_limit {
                let remaining = limit - used;
                let pct = if limit > 0.0 {
                    (remaining / limit * 100.0).round() as u32
                } else {
                    0
                };
                return Some(format!("OR: ${:.2} ({}%)", remaining, pct));
            }
        }
        None
    }

    /// Format a more detailed balance string for tooltips or logs.
    pub fn format_detailed(&self) -> String {
        if let Some(err) = &self.error {
            return format!("OR: error - {}", err);
        }
        match (
            self.credits_remaining,
            self.credits_used,
            self.credits_limit,
            self.is_free_trial,
        ) {
            (Some(rem), Some(used), Some(lim), Some(free)) => {
                let pct = if lim > 0.0 {
                    (rem / lim * 100.0).round() as u32
                } else {
                    0
                };
                format!(
                    "OpenRouter: ${:.2} remaining of ${:.2} ({}% left){} • ${:.2} used",
                    rem,
                    lim,
                    pct,
                    if free { " (free trial)" } else { "" },
                    used
                )
            }
            (Some(rem), Some(used), Some(lim), None) => {
                let pct = if lim > 0.0 {
                    (rem / lim * 100.0).round() as u32
                } else {
                    0
                };
                format!(
                    "OpenRouter: ${:.2} remaining of ${:.2} ({}% left) • ${:.2} used",
                    rem, lim, pct, used
                )
            }
            (Some(rem), _, Some(lim), _) => {
                let pct = if lim > 0.0 {
                    (rem / lim * 100.0).round() as u32
                } else {
                    0
                };
                format!("OpenRouter: ${:.2} / ${:.2} ({}%)", rem, lim, pct)
            }
            (Some(rem), _, _, _) => format!("OpenRouter: ${:.2}", rem),
            _ => "OpenRouter: unknown".to_string(),
        }
    }
}

/// Client for fetching OpenRouter account balance.
pub struct OpenRouterClient {
    client: Client,
    api_key: String,
    cache: Arc<Mutex<OpenRouterBalance>>,
}

impl OpenRouterClient {
    /// Create a new client with the given API key.
    pub fn new(api_key: String) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            client,
            api_key,
            cache: Arc::new(Mutex::new(OpenRouterBalance::default())),
        }
    }

    /// Get the cached balance, fetching a fresh one if needed.
    pub async fn get_balance(&self) -> OpenRouterBalance {
        // Check if we have a fresh cached value
        {
            let cache = self.cache.lock().unwrap();
            if cache.is_fresh() {
                return cache.clone();
            }
        }

        // Fetch fresh balance
        let balance = self.fetch_balance().await;

        // Update cache
        {
            let mut cache = self.cache.lock().unwrap();
            *cache = balance.clone();
        }

        balance
    }

    /// Force refresh the balance (bypass cache).
    pub async fn refresh_balance(&self) -> OpenRouterBalance {
        let balance = self.fetch_balance().await;
        let mut cache = self.cache.lock().unwrap();
        *cache = balance.clone();
        balance
    }

    async fn fetch_balance(&self) -> OpenRouterBalance {
        // Try the credits endpoint first
        match self.fetch_credits().await {
            Ok(balance) => return balance,
            Err(e) => {
                // Fall back to auth/key endpoint
                match self.fetch_auth_key().await {
                    Ok(balance) => return balance,
                    Err(_) => {
                        return OpenRouterBalance {
                            error: Some(e.to_string()),
                            ..Default::default()
                        };
                    }
                }
            }
        }
    }

    async fn fetch_credits(&self) -> Result<OpenRouterBalance> {
        let resp = self
            .client
            .get(OPENROUTER_CREDITS_URL)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {}", resp.status()));
        }

        let data: CreditsResponse = resp.json().await?;
        let remaining = data.data.total_credits - data.data.total_usage;

        Ok(OpenRouterBalance {
            credits_remaining: Some(remaining.max(0.0)),
            credits_used: Some(data.data.total_usage),
            credits_limit: Some(data.data.total_credits),
            last_fetched: Some(Instant::now()),
            ..Default::default()
        })
    }

    async fn fetch_auth_key(&self) -> Result<OpenRouterBalance> {
        let resp = self
            .client
            .get(OPENROUTER_AUTH_KEY_URL)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {}", resp.status()));
        }

        let data: AuthKeyResponse = resp.json().await?;

        let (remaining, used, limit) = match (data.data.limit, data.data.usage) {
            (Some(lim), Some(used)) => (lim - used, used, lim),
            (Some(lim), None) => (lim, 0.0, lim),
            (None, Some(used)) => (0.0, used, used),
            (None, None) => (0.0, 0.0, 0.0),
        };

        Ok(OpenRouterBalance {
            credits_remaining: Some(remaining.max(0.0)),
            credits_used: Some(used),
            credits_limit: Some(limit),
            is_free_trial: data.data.is_free_trial,
            last_fetched: Some(Instant::now()),
            ..Default::default()
        })
    }
}

/// Try to get the OpenRouter API key from environment variables.
pub fn get_openrouter_api_key() -> Option<String> {
    // Check common environment variable names
    for var in [
        "OPENROUTER_API_KEY",
        "OPEN_ROUTER_API_KEY",
        "PI_OPENROUTER_API_KEY",
    ] {
        if let Ok(key) = std::env::var(var) {
            if !key.trim().is_empty() {
                return Some(key.trim().to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_balance_format_short() {
        let balance = OpenRouterBalance {
            credits_remaining: Some(10.50),
            credits_used: Some(5.0),
            credits_limit: Some(15.50),
            ..Default::default()
        };
        assert_eq!(balance.format_short(), Some("OR: $10.50 (68%)".to_string()));
    }

    #[test]
    fn test_balance_format_short_no_limit() {
        let balance = OpenRouterBalance {
            credits_remaining: Some(25.0),
            credits_used: None,
            credits_limit: None,
            ..Default::default()
        };
        assert_eq!(balance.format_short(), Some("OR: $25.00".to_string()));
    }

    #[test]
    fn test_balance_format_short_from_used_and_limit() {
        let balance = OpenRouterBalance {
            credits_remaining: None,
            credits_used: Some(3.0),
            credits_limit: Some(10.0),
            ..Default::default()
        };
        assert_eq!(balance.format_short(), Some("OR: $7.00 (70%)".to_string()));
    }

    #[test]
    fn test_balance_format_detailed() {
        let balance = OpenRouterBalance {
            credits_remaining: Some(10.50),
            credits_used: Some(5.0),
            credits_limit: Some(15.50),
            is_free_trial: Some(true),
            ..Default::default()
        };
        let detailed = balance.format_detailed();
        assert!(detailed.contains("$10.50"));
        assert!(detailed.contains("$15.50"));
        assert!(detailed.contains("68%"));
        assert!(detailed.contains("free trial"));
    }
}
