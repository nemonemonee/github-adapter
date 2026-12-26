use crate::policy::{Gate, ReplayPolicy};
use adapter_protocol::{AdapterError, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const DEFAULT_MODEL_PRIORITY: &[&str] = &["gpt-6.3-astra", "gpt-6-astra", "gpt-5.6-sol"];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Mai,
    Github,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AccountScope {
    pub provider: Provider,
    pub account: String,
}

impl AccountScope {
    pub fn new(provider: Provider, account: impl Into<String>) -> Result<Self> {
        let account = account.into();
        if account.trim().is_empty() {
            return Err(AdapterError::invalid(
                "An explicit account/upstream scope is required.",
            ));
        }
        let account = if provider == Provider::Github {
            account.to_ascii_lowercase()
        } else {
            account
        };
        Ok(Self { provider, account })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Capability<T> {
    Unknown,
    Unsupported,
    Supported(T),
}

#[derive(Clone, Debug)]
pub struct AvailableProvider {
    pub scope: AccountScope,
    pub models: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectedRoute {
    pub scope: AccountScope,
    pub model: String,
}

fn ranks(models: &[String]) -> Result<HashMap<&str, usize>> {
    let mut ranks = HashMap::with_capacity(models.len());
    if models.is_empty()
        || models.iter().enumerate().any(|(rank, id)| {
            id.is_empty() || id.trim() != id || ranks.insert(id.as_str(), rank).is_some()
        })
    {
        return Err(AdapterError::invalid(
            "Model priority must be a nonempty ordered list of unique, nonempty IDs.",
        ));
    }
    Ok(ranks)
}

pub fn validate_priority(models: &[String]) -> Result<()> {
    ranks(models).map(drop)
}

pub fn select(available: &[AvailableProvider], priority: &[String]) -> Result<SelectedRoute> {
    let ranks = ranks(priority)?;
    let mut providers = HashSet::new();
    let mut best: Option<(usize, &AccountScope)> = None;
    // Validate the entire snapshot, even if the first entry is the top choice.
    for provider in available {
        let scope = &provider.scope;
        if !providers.insert(scope.provider) {
            return Err(AdapterError::invalid(
                "Only one configured account per provider is allowed.",
            ));
        }
        let mut seen = HashSet::with_capacity(provider.models.len());
        for model in &provider.models {
            if model.trim().is_empty() || model.trim() != model || !seen.insert(model) {
                return Err(AdapterError::upstream(
                    "The provider returned invalid or duplicate model IDs.",
                ));
            }
            let Some(&rank) = ranks.get(model.as_str()) else {
                continue;
            };
            if best.is_none_or(|(old, previous)| {
                Gate::preferred(
                    rank,
                    scope.provider == Provider::Mai,
                    old,
                    previous.provider == Provider::Mai,
                )
            }) {
                best = Some((rank, scope));
            }
        }
    }
    if let Some((rank, scope)) = best {
        return Ok(SelectedRoute {
            scope: scope.clone(),
            model: priority[rank].clone(),
        });
    }
    Err(AdapterError::new(
        503,
        "no_preferred_model",
        "No configured preferred model is available. No unranked model or alternate account was selected.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(provider: Provider, models: &[&str]) -> AvailableProvider {
        AvailableProvider {
            scope: AccountScope::new(provider, "synthetic-account").unwrap(),
            models: models.iter().map(|model| model.to_string()).collect(),
        }
    }

    fn priority() -> Vec<String> {
        DEFAULT_MODEL_PRIORITY
            .iter()
            .map(|model| model.to_string())
            .collect()
    }

    #[test]
    fn model_priority_precedes_the_mai_tie_break() {
        let sources = [
            source(Provider::Mai, &["gpt-5.6-sol"]),
            source(Provider::Github, &["gpt-6-astra"]),
        ];
        let selected = select(&sources, &priority()).unwrap();
        assert_eq!(selected.scope.provider, Provider::Github);
        assert_eq!(selected.model, "gpt-6-astra");
    }

    #[test]
    fn mai_wins_a_same_model_tie_independently_of_discovery_order() {
        let sources = [
            source(Provider::Github, &["gpt-6-astra"]),
            source(Provider::Mai, &["gpt-6-astra"]),
        ];
        assert_eq!(
            select(&sources, &priority()).unwrap().scope.provider,
            Provider::Mai
        );
    }

    #[test]
    fn unknown_models_are_not_implicitly_ranked() {
        let sources = [source(Provider::Github, &["future-model"])];
        assert_eq!(select(&sources, &priority()).unwrap_err().status, 503);
        assert_eq!(
            select(&sources, &["future-model".into()]).unwrap().model,
            "future-model"
        );
    }

    #[test]
    fn priorities_and_duplicate_provider_accounts_are_rejected() {
        for models in [vec![], vec!["".into()], vec!["same".into(), "same".into()]] {
            assert!(validate_priority(&models).is_err());
        }
        assert!(
            select(
                &[
                    source(Provider::Github, &["gpt-6-astra"]),
                    source(Provider::Github, &["gpt-6-astra"])
                ],
                &priority(),
            )
            .is_err()
        );
    }

    #[test]
    fn discovery_order_cannot_override_the_first_ranked_verified_route() {
        // Include an explicitly unranked future model and the empty catalog.
        let models = ["a", "b", "c", "future"];
        let priority: Vec<_> = models[..3].iter().map(|&s| s.to_owned()).collect();
        let catalog = |provider, mask: u32| {
            let mut entry = source(provider, &[]);
            entry.scope.account = format!("{provider:?}").to_ascii_lowercase();
            for (i, id) in models.iter().enumerate().rev() {
                if mask & (1 << i) != 0 {
                    entry.models.push(id.to_string());
                }
            }
            entry
        };
        for a in 0..16 {
            for b in 0..16 {
                let mut pair = [catalog(Provider::Mai, a), catalog(Provider::Github, b)];
                // Independent oracle: walk priorities, then check MAI before GitHub.
                let expected = priority.iter().find_map(|id| {
                    pair.iter()
                        .find(|entry| entry.models.contains(id))
                        .map(|entry| SelectedRoute {
                            scope: entry.scope.clone(),
                            model: id.clone(),
                        })
                });
                for _ in 0..2 {
                    let selected = select(&pair, &priority);
                    match &expected {
                        Some(route) => assert_eq!(&selected.unwrap(), route),
                        None => assert_eq!(selected.unwrap_err().status, 503),
                    }
                    pair.reverse();
                }
            }
        }
    }

    #[test]
    fn a_winning_route_does_not_mask_a_malformed_later_catalog() {
        for bad in [&["bad", "bad"][..], &[" spaced"], &[""]] {
            let providers = [
                source(Provider::Mai, &["gpt-6-astra"]),
                source(Provider::Github, bad),
            ];
            assert_eq!(select(&providers, &priority()).unwrap_err().status, 502);
        }
    }
}
