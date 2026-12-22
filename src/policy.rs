//! Abuse controls. Without a policy any project key is accepted, within the default storage
//! budgets.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;

pub const DEFAULT_STORAGE_BUDGET_BYTES: u64 = 5 << 30;
pub const DEFAULT_PROJECT_BUDGET_BYTES: u64 = 1 << 30;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// When set, only these project keys are accepted.
    pub projects: Option<HashMap<String, Project>>,
    /// Reports accepted per minute for one project key from one address.
    pub rate_per_minute: Option<u32>,
    /// Bytes kept across all projects, reports plus attachments; past it new reports are refused.
    #[serde(default = "default_storage_budget")]
    pub storage_budget_bytes: u64,
    /// The same limit for each project, unless the project sets its own.
    #[serde(default = "default_project_budget")]
    pub project_budget_bytes: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            projects: None,
            rate_per_minute: None,
            storage_budget_bytes: DEFAULT_STORAGE_BUDGET_BYTES,
            project_budget_bytes: DEFAULT_PROJECT_BUDGET_BYTES,
        }
    }
}

const fn default_storage_budget() -> u64 {
    DEFAULT_STORAGE_BUDGET_BYTES
}

const fn default_project_budget() -> u64 {
    DEFAULT_PROJECT_BUDGET_BYTES
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    /// When not empty, the request `Origin` must be one of these.
    #[serde(default)]
    pub origins: Vec<String>,
    pub storage_budget_bytes: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
    UnknownProject,
    Origin,
}

impl Policy {
    pub fn parse(json: Option<&str>) -> serde_json::Result<Self> {
        json.filter(|s| !s.trim().is_empty())
            .map_or_else(|| Ok(Self::default()), serde_json::from_str)
    }

    pub fn admit(&self, project: &str, origin: Option<&str>) -> Result<(), Denied> {
        let Some(projects) = &self.projects else { return Ok(()) };
        let rules = projects.get(project).ok_or(Denied::UnknownProject)?;
        if rules.origins.is_empty() || origin.is_some_and(|o| rules.origins.iter().any(|a| a == o))
        {
            Ok(())
        } else {
            Err(Denied::Origin)
        }
    }

    #[must_use]
    pub fn project_budget(&self, project: &str) -> u64 {
        self.projects
            .as_ref()
            .and_then(|projects| projects.get(project)?.storage_budget_bytes)
            .unwrap_or(self.project_budget_bytes)
    }
}

/// The rate limit bucket of an address: IPv6 hosts usually own a whole /64.
#[must_use]
pub fn rate_key(address: &str) -> String {
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V6(ip)) => match ip.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => format!("{}/64", Ipv6Addr::from(u128::from(ip) & !u128::from(u64::MAX))),
        },
        Ok(IpAddr::V4(ip)) => ip.to_string(),
        Err(_) => address.to_owned(),
    }
}

const WINDOW: Duration = Duration::from_secs(60);
const TRACKED: usize = 10_000;

#[derive(Default)]
pub struct Limiter {
    windows: Mutex<HashMap<String, (Instant, u32)>>,
}

impl Limiter {
    pub fn allow(&self, per_minute: Option<u32>, project: &str, address: &str) -> bool {
        let Some(limit) = per_minute else { return true };
        let now = Instant::now();
        let mut windows = self.windows.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if windows.len() >= TRACKED {
            windows.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
        }
        let (start, count) = windows.entry(format!("{project} {address}")).or_insert((now, 0));
        if now.duration_since(*start) >= WINDOW {
            (*start, *count) = (now, 0);
        }
        *count += 1;
        *count <= limit
    }
}

#[cfg(test)]
mod tests {
    use super::{Denied, Limiter, Policy, rate_key};

    #[test]
    fn no_policy_accepts_everything() {
        let policy = Policy::parse(None).unwrap();
        assert_eq!(policy.admit("anything", None), Ok(()));
        assert!(Limiter::default().allow(policy.rate_per_minute, "anything", "1.2.3.4"));
    }

    #[test]
    fn listed_projects_and_origins_are_enforced() {
        let policy = Policy::parse(Some(
            r#"{"projects":{"shop":{"origins":["https://shop.example"]},"open":{}}}"#,
        ))
        .unwrap();
        assert_eq!(policy.admit("shop", Some("https://shop.example")), Ok(()));
        assert_eq!(policy.admit("shop", Some("https://evil.example")), Err(Denied::Origin));
        assert_eq!(policy.admit("shop", None), Err(Denied::Origin));
        assert_eq!(policy.admit("open", None), Ok(()));
        assert_eq!(policy.admit("other", None), Err(Denied::UnknownProject));
    }

    #[test]
    fn the_limiter_counts_per_project_and_address() {
        let limiter = Limiter::default();
        assert!(limiter.allow(Some(2), "shop", "1.2.3.4"));
        assert!(limiter.allow(Some(2), "shop", "1.2.3.4"));
        assert!(!limiter.allow(Some(2), "shop", "1.2.3.4"));
        assert!(limiter.allow(Some(2), "shop", "5.6.7.8"));
    }

    #[test]
    fn storage_budgets_default_and_can_be_set_per_project() {
        let policy = Policy::parse(None).unwrap();
        assert_eq!(policy.storage_budget_bytes, super::DEFAULT_STORAGE_BUDGET_BYTES);
        assert_eq!(policy.project_budget("any"), super::DEFAULT_PROJECT_BUDGET_BYTES);
        let policy = Policy::parse(Some(
            r#"{"projects":{"big":{"storage_budget_bytes":9},"plain":{}},"project_budget_bytes":5}"#,
        ))
        .unwrap();
        assert_eq!(policy.storage_budget_bytes, super::DEFAULT_STORAGE_BUDGET_BYTES);
        assert_eq!((policy.project_budget("big"), policy.project_budget("plain")), (9, 5));
    }

    #[test]
    fn ipv6_addresses_share_a_bucket_per_64() {
        assert_eq!(rate_key("2001:db8:1:2:aaaa::1"), "2001:db8:1:2::/64");
        assert_eq!(rate_key("2001:db8:1:2:ffff:ffff:ffff:ffff"), "2001:db8:1:2::/64");
        assert_ne!(rate_key("2001:db8:1:3::1"), rate_key("2001:db8:1:2::1"));
        assert_eq!(rate_key("::ffff:203.0.113.4"), "203.0.113.4");
        assert_eq!((rate_key("203.0.113.4"), rate_key("-")), ("203.0.113.4".into(), "-".into()));
    }

    #[test]
    fn an_unknown_policy_field_is_an_error() {
        assert!(Policy::parse(Some(r#"{"rate":1}"#)).is_err());
    }
}
