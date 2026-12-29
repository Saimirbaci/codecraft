//! How an agent is paid for, which decides what its usage means in money.
//!
//! - **Subscription** (Claude Pro/Max, ChatGPT Plus/Pro, …): a flat plan, not billed per token.
//!   Its usage is shown as tokens and plan limits; the API-equivalent price is only a "value".
//! - **API key**: billed per token at the provider's list prices, so the estimate is spend.
//! - **OpenRouter**: billed per request by OpenRouter; the real cost comes from OpenRouter (the
//!   `usage.cost` of each reply and the key's usage), never from our price table.

use serde::{Deserialize, Serialize};

use crate::Agent;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Billing {
    #[default]
    Subscription,
    Api,
    Openrouter,
}

impl Billing {
    pub const ALL: [Billing; 3] = [Billing::Subscription, Billing::Api, Billing::Openrouter];

    pub fn id(self) -> &'static str {
        match self {
            Billing::Subscription => "subscription",
            Billing::Api => "api",
            Billing::Openrouter => "openrouter",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Billing::Subscription => "Subscription",
            Billing::Api => "API key",
            Billing::Openrouter => "OpenRouter",
        }
    }

    pub fn from_id(id: &str) -> Option<Billing> {
        Billing::ALL.into_iter().find(|b| b.id() == id)
    }

    /// What an agent usually runs on: the plan CLIs on subscriptions, Prime Agent through
    /// OpenRouter (its telemetry says so), DeepSeek Harness on an API key.
    pub fn default_for(agent: Agent) -> Billing {
        match agent {
            Agent::Prime => Billing::Openrouter,
            Agent::Deepseek => Billing::Api,
            Agent::Claude | Agent::Codex | Agent::Grok | Agent::Antigravity => Billing::Subscription,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_and_defaults() {
        for b in Billing::ALL {
            assert_eq!(Billing::from_id(b.id()), Some(b));
        }
        assert_eq!(Billing::from_id("card"), None);
        assert_eq!(Billing::default_for(Agent::Claude), Billing::Subscription);
        assert_eq!(Billing::default_for(Agent::Prime), Billing::Openrouter);
        assert_eq!(serde_json::to_string(&Billing::Openrouter).unwrap(), "\"openrouter\"");
    }
}
