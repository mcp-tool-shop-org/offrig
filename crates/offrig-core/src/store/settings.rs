use rusqlite::{OptionalExtension, params};

use crate::error::{Error, Result};

use super::budget::Provider;
use super::{Store, db};

/// Where a provider's cap comes from in one project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapSource {
    /// The provider's own explicit cap.
    Own,
    /// No cap of its own: it falls back to the overall `budget_cap`.
    Overall,
    /// Neither is set, so the cap is 0 and nothing is allowed.
    NotSet,
}

impl CapSource {
    pub fn as_str(self) -> &'static str {
        match self {
            CapSource::Own => "own",
            CapSource::Overall => "overall",
            CapSource::NotSet => "not set",
        }
    }
}

impl Store {
    /// Set the cap. It can never go below what is already spent plus what is
    /// committed to open plans: money allocated to a running plan stays allocated, so
    /// a cap change can't strand a training run mid-way. The lowest cap
    /// ([`super::Budget::floor`]) leaves nothing for a new plan.
    ///
    /// How the caps combine (the rule every check follows):
    /// - Each provider has its own cap (`budget_cap.<provider>`). A provider with no
    ///   explicit cap falls back to the overall `budget_cap`, so a project that only
    ///   ever set one cap behaves exactly as before, with no migration.
    /// - The overall `budget_cap` is also a ceiling over everything spent. If it is
    ///   missing, there is no ceiling only when at least one provider cap is set
    ///   explicitly; if nothing at all is set, the cap is 0 and nothing is allowed.
    /// - A spend must fit BOTH its provider's remaining and the overall remaining
    ///   (when a ceiling exists).
    pub fn set_budget_cap(&self, usd: f64) -> Result<()> {
        if !(usd.is_finite() && usd >= 0.0) {
            return Err(Error::Refused(format!(
                "budget cap {usd} must be a non-negative amount"
            )));
        }
        // The floor comes from the ledger alone, so a corrupt cap can always be replaced.
        let b = self.ledger_floor(None)?;
        if usd + 1e-9 < b.floor() {
            return Err(Error::Refused(format!(
                "the cap can't go below ${:.2}: ${:.2} is spent and ${:.2} is committed to open plans and completions. ${:.2} stops new paid sessions and leaves running ones alone",
                b.floor(),
                b.spent,
                b.committed,
                b.floor()
            )));
        }
        self.put_setting("budget_cap", usd)
    }

    /// Set one provider's cap, under the same rule as [`Store::set_budget_cap`]: not
    /// below that provider's own spent plus committed, and a non-negative finite amount.
    pub fn set_provider_cap(&self, provider: Provider, usd: f64) -> Result<()> {
        if !(usd.is_finite() && usd >= 0.0) {
            return Err(Error::Refused(format!(
                "{provider} budget cap {usd} must be a non-negative amount"
            )));
        }
        let b = self.ledger_floor(Some(provider))?;
        if usd + 1e-9 < b.floor() {
            return Err(Error::Refused(format!(
                "the {provider} cap can't go below ${:.2}: ${:.2} is spent and ${:.2} is committed to open {provider} plans and completions. ${:.2} stops new {provider} spending and leaves running work alone",
                b.floor(),
                b.spent,
                b.committed,
                b.floor()
            )));
        }
        self.put_setting(provider.setting_key(), usd)
    }

    /// Remove the overall ceiling. Allowed only when every provider has its own explicit
    /// cap; otherwise the provider without one would be left with no cap at all (it
    /// would have been using the overall value).
    pub fn clear_budget_cap(&self) -> Result<()> {
        for p in Provider::ALL {
            if self.cap_setting(p.setting_key())?.is_none() {
                return Err(Error::Refused(format!(
                    "the overall cap can't be cleared while the {p} cap is unset: it is the {p} cap today. Set it with `offrig budget --provider {p} <usd>` first"
                )));
            }
        }
        self.conn
            .execute("DELETE FROM settings WHERE key = 'budget_cap'", [])
            .map_err(db("clearing the overall budget cap"))?;
        Ok(())
    }

    fn put_setting(&self, key: &str, usd: f64) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO settings(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, usd.to_string()],
            )
            .map_err(db("setting the budget cap"))?;
        Ok(())
    }

    /// An explicit cap, or `None` when the key is absent (or not a number).
    fn cap_setting(&self, key: &str) -> Result<Option<f64>> {
        let v: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(db("reading the budget cap"))?;
        // Absent is "not set". Present but unreadable (garbage, NaN, inf, negative) fails
        // closed: no spend is allowed until a person sets the cap again.
        match v {
            None => Ok(None),
            Some(text) => match text.trim().parse::<f64>() {
                Ok(c) if c.is_finite() && c >= 0.0 => Ok(Some(c)),
                _ => Err(Error::Refused(format!(
                    "the setting {key} holds {text:?}, which is not a usable cap; nothing is spent until a person sets it again with `offrig budget`"
                ))),
            },
        }
    }

    /// The cap in force for one provider: its own, else the overall one, else 0.
    pub(super) fn provider_cap(&self, p: Provider) -> Result<f64> {
        Ok(match self.cap_setting(p.setting_key())? {
            Some(c) => c,
            None => self.cap_setting("budget_cap")?.unwrap_or(0.0),
        })
    }

    /// The overall cap in force, or `None` when there is no overall ceiling (no
    /// overall cap, but at least one provider cap set explicitly).
    pub(super) fn overall_ceiling(&self) -> Result<Option<f64>> {
        if let Some(c) = self.cap_setting("budget_cap")? {
            return Ok(Some(c));
        }
        for p in Provider::ALL {
            if self.cap_setting(p.setting_key())?.is_some() {
                return Ok(None);
            }
        }
        Ok(Some(0.0))
    }

    /// True when an overall ceiling is in force.
    pub fn has_overall_ceiling(&self) -> Result<bool> {
        Ok(self.overall_ceiling()?.is_some())
    }

    /// Where the provider's cap comes from: its own, the overall one, or nowhere.
    pub fn cap_source(&self, p: Provider) -> Result<CapSource> {
        Ok(if self.cap_setting(p.setting_key())?.is_some() {
            CapSource::Own
        } else if self.cap_setting("budget_cap")?.is_some() {
            CapSource::Overall
        } else {
            CapSource::NotSet
        })
    }

    /// True when the provider has its own explicit cap (not the overall fallback).
    pub fn provider_cap_is_explicit(&self, p: Provider) -> Result<bool> {
        Ok(self.cap_setting(p.setting_key())?.is_some())
    }

    // ---- settings (small key/value facts, e.g. watchdog heartbeats)

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO settings(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(db("writing a setting"))?;
        Ok(())
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(db("reading a setting"))
    }

    /// Clear a setting by exact key.
    pub fn clear_setting(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM settings WHERE key = ?1", params![key])
            .map_err(db("clearing a setting"))?;
        Ok(())
    }

    /// Draw 128 bits directly from the operating system CSPRNG (`getrandom`) as lowercase hex.
    pub fn random_hex_128(&self) -> Result<String> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| Error::Refused(format!("OS RNG failed: {e}")))?;
        let mut out = String::with_capacity(32);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        Ok(out)
    }

    /// Read all `(key, value)` pairs whose key begins with `prefix`.
    pub fn settings_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let mut st = self
            .conn
            .prepare("SELECT key, value FROM settings WHERE key LIKE ?1 ORDER BY key")
            .map_err(db("preparing prefixed settings read"))?;
        let rows = st
            .query_map(params![format!("{prefix}%")], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map_err(db("reading prefixed settings"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db("reading prefixed settings"))?;
        Ok(rows)
    }

    // ---- lanes and per-plan metadata (stored in settings to keep schema compatible)

    /// The lane a plan recorded (`offrig_plan` or the launch writes it). `None` is the
    /// plain lane: every plan made before lanes existed. Kept in settings, not a plans
    /// column, so the schema stays v3 and an older offrig or a watchdog still running
    /// from one keeps reading this database.
    pub fn plan_lane(&self, plan_id: i64) -> Result<Option<String>> {
        self.setting(&format!("plan_lane:{plan_id}"))
    }

    pub fn set_plan_lane(&self, plan_id: i64, tag: &str) -> Result<()> {
        self.set_setting(&format!("plan_lane:{plan_id}"), tag)
    }

    /// The host CUDA floor a plan was made with (`offrig_plan` writes it from the
    /// profile). `None` for a plan made without one, and for plans from before this
    /// existed: the launch then uses the profile's own. Kept in settings for the same
    /// reason as the lane: the schema stays v3.
    pub fn plan_min_cuda(&self, plan_id: i64) -> Result<Option<String>> {
        self.setting(&format!("plan_min_cuda:{plan_id}"))
    }

    pub fn set_plan_min_cuda(&self, plan_id: i64, version: &str) -> Result<()> {
        self.set_setting(&format!("plan_min_cuda:{plan_id}"), version)
    }

    /// The exact host CUDA list a plan was made with (`offrig_plan` writes it from
    /// the profile's `cuda_versions`). `None` when the plan used a floor, or none.
    /// Kept in settings, like the floor, so the schema stays v3. The value is a
    /// JSON array of version strings, in the profile's order.
    pub fn plan_cuda_versions(&self, plan_id: i64) -> Result<Option<Vec<String>>> {
        let Some(raw) = self.setting(&format!("plan_cuda_versions:{plan_id}"))? else {
            return Ok(None);
        };
        serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| crate::error::Error::decode("plan cuda versions", e))
    }

    pub fn set_plan_cuda_versions(&self, plan_id: i64, versions: &[String]) -> Result<()> {
        let raw = serde_json::to_string(versions)
            .map_err(|e| crate::error::Error::decode("plan cuda versions", e))?;
        self.set_setting(&format!("plan_cuda_versions:{plan_id}"), &raw)
    }

    /// How long the plan's launch may wait for capacity, in minutes (`offrig_plan`
    /// `wait_minutes`). `None` means the profile's `wait_for_gpu_minutes`. Kept in
    /// settings like the lane and the CUDA floor, so the schema stays v3.
    pub fn plan_wait_minutes(&self, plan_id: i64) -> Result<Option<u32>> {
        Ok(self
            .setting(&format!("plan_wait_minutes:{plan_id}"))?
            .and_then(|v| v.parse().ok()))
    }

    pub fn set_plan_wait_minutes(&self, plan_id: i64, minutes: u32) -> Result<()> {
        self.set_setting(
            &format!("plan_wait_minutes:{plan_id}"),
            &minutes.to_string(),
        )
    }

    /// The container disk size (GB) a plan asked for, overriding the profile's
    /// `container_disk_gb` (`offrig_plan` `container_disk_gb`). `None` means the profile's.
    /// Kept in settings like the lane and the CUDA floor, so the schema stays v3.
    pub fn plan_container_disk_gb(&self, plan_id: i64) -> Result<Option<u32>> {
        Ok(self
            .setting(&format!("plan_container_disk_gb:{plan_id}"))?
            .and_then(|v| v.parse().ok()))
    }

    pub fn set_plan_container_disk_gb(&self, plan_id: i64, gb: u32) -> Result<()> {
        self.set_setting(
            &format!("plan_container_disk_gb:{plan_id}"),
            &gb.to_string(),
        )
    }

    pub fn plan_self_stop(&self, plan_id: i64) -> Result<Option<String>> {
        self.setting(&format!("plan_self_stop:{plan_id}"))
    }

    pub fn set_plan_self_stop(&self, plan_id: i64, status: &str) -> Result<()> {
        self.set_setting(&format!("plan_self_stop:{plan_id}"), status)
    }

    /// The rented pod's actual hourly price recorded at launch/watchdog poll so
    /// closing a self-deleted plan books at its real rate even if `get_pod` 404s.
    pub fn plan_cost_per_hr(&self, plan_id: i64) -> Result<Option<f64>> {
        Ok(self
            .setting(&format!("plan_cost_per_hr:{plan_id}"))?
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|&r| r > 0.0 && r.is_finite()))
    }

    pub fn set_plan_cost_per_hr(&self, plan_id: i64, cost_per_hr: f64) -> Result<()> {
        if cost_per_hr > 0.0 && cost_per_hr.is_finite() {
            let keep = self
                .plan_cost_per_hr(plan_id)?
                .map_or(cost_per_hr, |prev| prev.max(cost_per_hr));
            self.set_setting(&format!("plan_cost_per_hr:{plan_id}"), &keep.to_string())?;
        }
        Ok(())
    }

    /// Last timestamp (unix seconds) when a pod attached to `plan_id` was seen alive
    /// via RunPod API polling (watchdog or `offrig_status`), so a gone-pod clamp
    /// never under-books below the last observed live poll.
    pub fn plan_last_seen(&self, plan_id: i64) -> Result<Option<i64>> {
        Ok(self
            .setting(&format!("plan_last_seen:{plan_id}"))?
            .and_then(|v| v.parse::<i64>().ok()))
    }

    pub fn set_plan_last_seen(&self, plan_id: i64, seen_at: i64) -> Result<()> {
        let keep = self
            .plan_last_seen(plan_id)?
            .map_or(seen_at, |prev| prev.max(seen_at));
        self.set_setting(&format!("plan_last_seen:{plan_id}"), &keep.to_string())
    }
}
