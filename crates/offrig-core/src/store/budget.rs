use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::error::Result;

use super::{Store, db};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Budget {
    pub cap: f64,
    /// Committed by open plans and held OpenRouter completions, not yet released.
    pub committed: f64,
    /// Recorded actual spend of closed plans and ended completions.
    pub spent: f64,
    pub remaining: f64,
}

impl Budget {
    /// The lowest the cap can be set: spent plus committed. At the floor nothing is
    /// left for a new plan, and every open plan keeps the money it was given.
    pub fn floor(&self) -> f64 {
        self.spent + self.committed
    }
}

/// Who is paid. Derived from the ledger row, never stored: a row that references a
/// plan is RunPod money, a row that references a completion is OpenRouter money
/// (the ledger's CHECK makes it exactly one), so no schema change is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    RunPod,
    OpenRouter,
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::RunPod, Provider::OpenRouter];

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::RunPod => "runpod",
            Provider::OpenRouter => "openrouter",
        }
    }

    pub fn parse(s: &str) -> Option<Provider> {
        match s.trim().to_ascii_lowercase().as_str() {
            "runpod" => Some(Provider::RunPod),
            "openrouter" => Some(Provider::OpenRouter),
            _ => None,
        }
    }

    /// The name people use: `RunPod`, `OpenRouter`.
    pub fn label(self) -> &'static str {
        match self {
            Provider::RunPod => "RunPod",
            Provider::OpenRouter => "OpenRouter",
        }
    }

    /// The `settings` key holding this provider's explicit cap.
    pub(super) fn setting_key(self) -> &'static str {
        match self {
            Provider::RunPod => "budget_cap.runpod",
            Provider::OpenRouter => "budget_cap.openrouter",
        }
    }

    /// The ledger predicate that selects this provider's rows.
    fn ledger_filter(self) -> &'static str {
        match self {
            Provider::RunPod => "plan_id IS NOT NULL",
            Provider::OpenRouter => "completion_id IS NOT NULL",
        }
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether `amount` fits in `remaining`. Anything not a clear fit, NaN included, is a no.
pub(crate) fn fits(amount: f64, remaining: f64) -> bool {
    matches!(
        amount.partial_cmp(&(remaining + 1e-9)),
        Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
    )
}

pub(super) struct Refusal {
    pub(super) scope: String,
    pub(super) remaining: f64,
    pub(super) cap: f64,
}

impl Store {
    /// The overall view. With an overall ceiling its cap is that ceiling; without one
    /// the cap is the sum of the provider caps in force.
    pub fn budget(&self) -> Result<Budget> {
        let cap = match self.overall_ceiling()? {
            Some(c) => c,
            None => {
                self.provider_cap(Provider::RunPod)? + self.provider_cap(Provider::OpenRouter)?
            }
        };
        let (committed, spent) = self.ledger_totals(None)?;
        Ok(Budget {
            cap,
            committed,
            spent,
            remaining: cap - committed - spent,
        })
    }

    /// One provider's view: its cap in force, and only its own ledger rows.
    pub fn budget_for(&self, provider: Provider) -> Result<Budget> {
        let cap = self.provider_cap(provider)?;
        let (committed, spent) = self.ledger_totals(Some(provider))?;
        Ok(Budget {
            cap,
            committed,
            spent,
            remaining: cap - committed - spent,
        })
    }

    /// Spent and committed from the ledger, without reading any cap.
    pub(super) fn ledger_floor(&self, provider: Option<Provider>) -> Result<Budget> {
        let (committed, spent) = self.ledger_totals(provider)?;
        Ok(Budget {
            cap: 0.0,
            committed,
            spent,
            remaining: 0.0,
        })
    }

    fn ledger_totals(&self, provider: Option<Provider>) -> Result<(f64, f64)> {
        let filter = provider.map_or("1 = 1", Provider::ledger_filter);
        let sum = |kind: &str| -> Result<f64> {
            self.conn
                .query_row(
                    &format!(
                        "SELECT COALESCE(SUM(amount), 0) FROM ledger WHERE kind = ?1 AND {filter}"
                    ),
                    params![kind],
                    |r| r.get(0),
                )
                .map_err(db("summing the ledger"))
        };
        let (commits, actuals, releases) = (sum("commit")?, sum("actual")?, sum("release")?);
        // A closed plan releases its whole commit and records its actual spend.
        Ok(((commits - releases).max(0.0), actuals))
    }

    /// Does `amount` fit the provider's remaining AND the overall remaining (when an
    /// overall ceiling exists)? `Some` names the cap that refused, the provider's first.
    pub(super) fn refusal(&self, provider: Provider, amount: f64) -> Result<Option<Refusal>> {
        let p = self.budget_for(provider)?;
        // Written so that anything not a clear "fits" (NaN included) refuses.
        if !fits(amount, p.remaining) {
            return Ok(Some(Refusal {
                scope: format!("{provider} cap"),
                remaining: p.remaining,
                cap: p.cap,
            }));
        }
        if self.overall_ceiling()?.is_some() {
            let o = self.budget()?;
            if !fits(amount, o.remaining) {
                return Ok(Some(Refusal {
                    scope: "overall cap".into(),
                    remaining: o.remaining,
                    cap: o.cap,
                }));
            }
        }
        Ok(None)
    }
}
